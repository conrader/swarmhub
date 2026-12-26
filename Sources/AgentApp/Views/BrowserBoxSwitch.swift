import AppKit
import SwiftUI

/// The server's Browser Box On/Off (`GET`/`POST /api/browser-box`), so nobody needs `swarmhub-herdr service browser
/// enable` in a terminal on the server. Settings → Servers shows it as a switch; a bot's Desktop tab offers "Turn on…"
/// while it is off. Turning on over rootful Docker asks first, then sends `allow_rootful`. A server that can set up by
/// itself what the box needs (`can_install`) is asked to, after one question. A refusal stays beside the control (never
/// the app's alert).
@MainActor final class BrowserBoxSwitch: ObservableObject {
    static let olderServer = "Update this server to use Browser Box."
    static let rootfulQuestion = "Docker on this server runs as root. The box is still isolated: its Chrome can’t reach this server or your network. Turn on?"
    /// One bot per server has the browser: the main bot, unless the person chose another here ("Browser bot"). Its
    /// tool is registered whether the box is on or off (`browser_box::browser_for`), so turning on needs no restart.
    static let turnedOn = "The Browser Box is on. The browser bot has it; its box starts the first time it is used."
    static let turnedOff = "The Browser Box is off. Running boxes were stopped; bots keep their browser profiles for when it is on again."

    @Published private(set) var status: HerdrClient.BrowserBoxServer? {
        didSet {
            // A setup that runs now replaces what an earlier one said.
            if installing { installRefusal = nil } else if oldValue?.installJob?.state == .running { settleInstall() }
        }
    }
    /// The server has no switch (older than workspace server 0.2.60).
    @Published private(set) var hidden = false
    @Published private(set) var busy = false
    @Published private(set) var switchingBrowserBot = false
    @Published private(set) var checking = false
    @Published private(set) var prepping = false
    @Published var problem: String?
    @Published private(set) var note: String?
    struct PendingPrep: Equatable, Sendable {
        let diagnosis: HerdrClient.BrowserBoxServer.Diagnosis
        let socket: String?
        let user: String?
    }

    @Published var confirmingRootful = false
    private var rootfulApproval: (daemon: String, target: String)?

    var rootfulMessage: String {
        guard let approval = rootfulApproval else { return Self.rootfulQuestion }
        return Self.rootfulQuestion + "\n\nDocker target: \(approval.target) · \(approval.daemon.prefix(12))"
    }
    /// Prep actions that grant root-equivalent Docker socket/group access ask for explicit confirmation bound to the diagnosed target.
    @Published var confirmingPrep: PendingPrep?
    /// The bot the person picked as the browser bot, waiting for their yes (`confirmBrowserBot`).
    @Published private(set) var proposedBrowserBot: String?
    /// The store's client for the server, set once a view is mounted.
    var client: @MainActor () throws -> HerdrClient = { throw HerdrClient.Failure.invalidURL }
    /// Optional one-click Docker preparation handler (configured for SSH servers).
    var prepareDocker: (@MainActor (HerdrClient.BrowserBoxServer) async throws -> String)?

    /// The question before the server sets up what the box needs.
    @Published var confirmingInstall = false
    /// The request for it is on its way.
    @Published private(set) var startingInstall = false
    /// A setup this switch saw ended with a working box: the view then shows which bot has the browser.
    @Published private(set) var justSetUp = false
    /// The last reading of the running setup got no answer; it goes on at the server.
    @Published private(set) var installSilent = false
    /// Why a setup did not start or stopped, when the server's job does not say.
    @Published private var installRefusal: String?
    /// The failed job the person already went past by turning the box on or off.
    private var settledJob: HerdrClient.BrowserBoxServer.InstallJob?
    /// Where the setup happens, as the question names it (`installPlace(for:)`).
    var installPlace = "this computer"
    /// Between two readings of a running setup.
    var installPause: Duration = .seconds(1)

    func load() async {
        do {
            let next = try await client().browserBoxServer()
            status = next
            hidden = next == nil
            problem = nil
            installSilent = false
        } catch {
            // A running setup goes on without an answer and is asked about again (`followInstall`).
            if installing { installSilent = true } else { problem = error.localizedDescription }
        }
    }

    func refreshStatus() async {
        guard !busy && !checking && !prepping else { return }
        checking = true
        problem = nil
        note = nil
        defer { checking = false }
        await load()
        if problem == nil, let status {
            if status.canTurnOn {
                note = status.rootful
                    ? "Docker is reachable (runs as root). Turn on Browser Box above to confirm and enable it."
                    : "Docker is ready. You can turn on Browser Box above."
            } else {
                note = Self.recheckSummary(for: status)
            }
        }
    }

    /// Requests Docker preparation: root-equivalent permission/install changes ask for confirmation first.
    func requestPrep() async {
        guard !busy && !checking && !prepping, let status, prepareDocker != nil else { return }
        if Self.prepRequiresConsent(status.diagnosis) {
            confirmingPrep = PendingPrep(diagnosis: status.diagnosis, socket: status.socket, user: status.user)
            return
        }
        await runPrep(expected: nil)
    }

    func confirmPrep(_ approved: PendingPrep? = nil) async {
        guard let confirmed = approved ?? confirmingPrep else { return }
        confirmingPrep = nil
        await runPrep(expected: confirmed)
    }

    func cancelPrep() { confirmingPrep = nil }

    nonisolated static func prepRequiresConsent(_ diagnosis: HerdrClient.BrowserBoxServer.Diagnosis) -> Bool {
        diagnosis == .permissionDenied || diagnosis == .notInstalled
    }

    /// What the person has to put right at the server; nothing while the server does it by itself.
    nonisolated static func showsDiagnostics(for status: HerdrClient.BrowserBoxServer) -> Bool {
        guard !status.installsItself, status.installJob?.state != .running else { return false }
        return !status.canTurnOn || status.diagnosis == .rootfulConsentRequired
    }

    func runPrep(expected: PendingPrep? = nil) async {
        guard !busy && !checking && !prepping, let initial = status, let prepareDocker else { return }
        prepping = true
        problem = nil
        note = nil
        defer { prepping = false }
        do {
            // Require a fresh status read immediately before executing privileged preparation.
            guard let fresh = try await client().browserBoxServer() else {
                hidden = true
                problem = Self.olderServer
                return
            }
            status = fresh
            let target = expected ?? PendingPrep(diagnosis: initial.diagnosis, socket: initial.socket, user: initial.user)
            guard fresh.diagnosis == target.diagnosis, fresh.socket == target.socket, fresh.user == target.user else {
                problem = "Docker status changed before preparation started. Review the updated status and try again."
                return
            }
            let summary = try await prepareDocker(fresh)
            await load()
            if problem == nil, let updated = self.status {
                if updated.canTurnOn {
                    note = updated.rootful
                        ? "\(summary) Docker is reachable (runs as root). Turn on Browser Box above to confirm and enable it."
                        : "\(summary) You can turn on Browser Box above."
                } else if updated.diagnosis == .permissionDenied {
                    let who = updated.user ?? "the workspace user"
                    problem = "Docker socket access is still denied for the running workspace process. Restart the user session on the server (for example, loginctl terminate-user \(who) or reboot) so the new docker group takes effect, then click Check again."
                } else {
                    problem = Self.recheckSummary(for: updated)
                }
            }
        } catch {
            let prepError = error.localizedDescription
            await load()
            if let updated = self.status, updated.canTurnOn {
                problem = nil
                note = updated.rootful
                    ? "Docker is reachable (runs as root). Turn on Browser Box above to confirm and enable it."
                    : "Docker is ready. You can turn on Browser Box above."
            } else {
                problem = prepError
            }
        }
    }

    nonisolated static func recheckSummary(for status: HerdrClient.BrowserBoxServer) -> String {
        switch status.diagnosis {
        case .permissionDenied:
            return "Docker socket access is still denied for the workspace user."
        case .daemonNotRunning:
            return "Docker is installed, but its daemon is still not running."
        case .notInstalled:
            return "No container runtime was detected yet."
        case .unsupportedRuntime:
            return status.isolationProblem.map(BrowserBox.inAppWords) ?? "The detected container runtime is not supported yet."
        case .rootfulConsentRequired:
            return "Docker is ready (runs as root) and waiting for confirmation."
        case .ready:
            return "Docker is ready."
        case .unavailable:
            return status.isolationProblem.map(BrowserBox.inAppWords) ?? "Docker did not answer yet."
        }
    }

    // MARK: Setting up what the box needs

    /// The server is setting it up now, whoever asked for it.
    var installing: Bool { status?.installJob?.state == .running }

    /// The box is off and the server can set up everything by itself: one click is enough.
    var offersSetup: Bool {
        guard let status, !status.enabled, status.installsItself else { return false }
        return !settingUp && installFailure == nil
    }

    /// Whether the setup window offers the browser: the server can set it up, or has all it needs and it is only off.
    /// An older server is not asked about there.
    var offersInSetupWindow: Bool {
        guard let status, !status.enabled else { return false }
        return status.installsItself || installing || installFailure != nil || (status.reportsSetup && status.canTurnOn)
    }

    /// The request is on its way or the server is at work.
    var settingUp: Bool { installing || startingInstall }

    /// Why the last setup did not end with a working box; nil while one runs and once the box works.
    var installFailure: String? {
        guard !installing, !startingInstall, let status, !(status.enabled && status.canTurnOn) else { return nil }
        if let installRefusal { return installRefusal }
        guard let job = status.installJob, job.state == .failed, job != settledJob else { return nil }
        return job.error.map(BrowserBox.inAppWords) ?? Self.installStopped
    }

    /// What VoiceOver says when it changes: each step once, without the counting, and how it ended.
    var installAnnouncement: String? {
        if let installFailure { return "\(Self.installFailed). \(installFailure)" }
        if installing { return Self.installStep(status?.installJob?.step) }
        return status?.installJob != nil && note == Self.turnedOn ? note : nil
    }

    var installMessage: String { Self.installMessage(bytes: status?.installBytes, place: installPlace) }

    func askInstall() {
        guard !busy, !installing, status?.installsItself == true else { return }
        confirmingInstall = true
    }

    func cancelInstall() { confirmingInstall = false }

    /// The person's yes to the question.
    func confirmInstall() async {
        confirmingInstall = false
        guard status?.installsItself == true else { return }
        await sendInstall()
    }

    /// "Set up", where the question's words are already beside the button. A second click finds the request on its way,
    /// or the setup running, and sends nothing. With nothing missing it only turns the box on.
    func setUp() async {
        guard let status else { return }
        if status.installsItself { await sendInstall() } else { await turn(on: true) }
    }

    /// "Try again": the person already said yes to this setup. When only turning on was left, that is all it does.
    func retryInstall() async {
        guard let status else { return }
        if status.canTurnOn, !status.canInstall { await turn(on: true) } else { await sendInstall() }
    }

    private func sendInstall() async {
        guard !busy && !checking && !prepping && !installing else { return }
        busy = true; startingInstall = true
        problem = nil; note = nil
        installRefusal = nil; settledJob = nil; installSilent = false; justSetUp = false
        defer { busy = false; startingInstall = false }
        do {
            status = try await client().installBrowserBox()
            if !installing { settleInstall() }
        } catch BrowserBox.Failure.notOnServer {
            problem = Self.olderServer
        } catch {
            let why = BrowserBox.inAppWords(error.localizedDescription)
            // The answer can be lost although the server began: its status says which.
            if let next = try? await client().browserBoxServer() { status = next }
            if !installing { installRefusal = why }
        }
    }

    /// The setup is over: the box is on, the job says why not, or it went away (the server restarted, say).
    private func settleInstall() {
        guard let status, !installing else { return }
        if status.enabled, status.canTurnOn || status.installJob?.state == .done {
            problem = nil
            note = Self.turnedOn
            justSetUp = true
        } else if status.installJob?.state != .failed {
            installRefusal = Self.installStopped
        }
    }

    /// Reads a running setup once a second until it ends. A view runs this only while it can be seen: the setup itself
    /// goes on at the server.
    func followInstall() async {
        while installing {
            do { try await Task.sleep(for: installPause) } catch { return }
            guard !busy else { continue }
            do {
                let next = try await client().browserBoxServer()
                guard !Task.isCancelled else { return }
                guard !busy else { continue }
                installSilent = false
                status = next
                hidden = next == nil
            } catch {
                guard !Task.isCancelled else { return }
                installSilent = true
            }
        }
    }

    /// For a view that does not show the switch itself (a bot's Browser view, the setup window): learns whether the
    /// server offers a setup, runs one or failed at one. It says nothing when there is no answer, and an older server
    /// changes nothing.
    func readOffer() async {
        guard !busy, let next = try? await client().browserBoxServer(), !busy, !Task.isCancelled else { return }
        if installing || next.reportsSetup { status = next }
    }

    /// What "Set up" does, beside it.
    var setupMessage: String {
        status?.installsItself == false ? Self.turnOnMessage(place: installPlace) : installMessage
    }

    /// Nobody was chosen: the server gives the browser to the main bot.
    nonisolated static let nobodyChosen = "Main bot (automatic)"
    nonisolated static let setupTitle = "Let your bots use a browser"
    nonisolated static let setupAction = "Set up"
    nonisolated static let installTitle = "Turn on the Browser Box?"
    nonisolated static let installConfirm = "Install and turn on"
    nonisolated static let installFailed = "The browser could not be set up"
    nonisolated static let installStopped = "The setup stopped before it finished."
    nonisolated static let installContinues = "You can leave this page. The setup continues."
    nonisolated static let installNoAnswer = "The server is not answering right now. Trying again…"

    nonisolated static func installPlace(for server: HerdrServer) -> String {
        server.kind == .local ? "this computer" : server.name
    }

    nonisolated static func installMessage(bytes: Int64?, place: String) -> String {
        let size = bytes.flatMap { $0 > 0 ? " The download is about \(Self.size($0))." : nil } ?? ""
        return "SwarmHub will download and set up what the browser needs on \(place).\(size) No administrator password is needed, and other programs are not changed."
    }

    /// Nothing is missing on the server: the box is only turned on.
    nonisolated static func turnOnMessage(place: String) -> String {
        "SwarmHub will turn on a private browser for your bots on \(place). Getting it ready the first time can take a few minutes."
    }

    /// The step in words; nil or one this app does not know is only "Setting up…".
    nonisolated static func installStep(_ step: HerdrClient.BrowserBoxServer.InstallJob.Step?) -> String {
        switch step {
        case .download: "Downloading…"
        case .unpack: "Unpacking…"
        case .start: "Starting…"
        case .enable: "Turning on…"
        case .unknown, nil: "Setting up…"
        }
    }

    /// The step with how far its download is.
    nonisolated static func installProgress(_ job: HerdrClient.BrowserBoxServer.InstallJob?) -> String {
        if job?.step == .download, let done = job?.doneBytes, let total = job?.totalBytes, total > 0 {
            return "Downloading \(size(min(done, total))) of \(size(total))"
        }
        return installStep(job?.step)
    }

    nonisolated static func size(_ bytes: Int64) -> String {
        let formatter = ByteCountFormatter()
        formatter.countStyle = .file
        formatter.allowsNonnumericFormatting = false
        return formatter.string(fromByteCount: bytes)
    }

    // MARK: Turning on and off

    /// On asks first when the server has to set something up (`confirmInstall`) or over rootful Docker
    /// (`confirmRootful`); everything else is sent at once.
    func turn(on: Bool) async {
        guard !busy, !installing else { return }
        problem = nil; note = nil
        if status == nil, !hidden { await load() }
        if hidden { problem = Self.olderServer; return }
        guard let status, !installing else { return }
        if on, status.installsItself {
            askInstall()
            return
        }
        if on, status.rootful {
            askRootful(status)
            return
        }
        await send(on: on, approvedDaemon: nil)
    }

    private func askRootful(_ observed: HerdrClient.BrowserBoxServer) {
        guard let daemon = observed.daemon, let target = observed.dockerTarget else {
            problem = "This server did not report a verified Docker target. Update the server or enable Browser Box from its terminal with an explicit Docker selection."
            return
        }
        rootfulApproval = (daemon, target)
        confirmingRootful = true
    }

    func confirmRootful() async {
        guard !busy, let approval = rootfulApproval else { return }
        cancelRootful()
        await send(on: true, approvedDaemon: approval.daemon)
    }

    func cancelRootful() {
        confirmingRootful = false
        rootfulApproval = nil
    }

    // MARK: Browser bot

    /// A change of holder the person confirmed: the store closes `from`'s box window and connection.
    struct Move: Equatable { let from: String?; let to: String? }

    /// A bot the picker lists, with what may suggest it for browser work.
    struct Candidate: Equatable { let id: String; let name: String; let mission: String? }

    /// The picker's choice: nothing changes until the person says yes.
    func propose(bot: String?) {
        guard status?.bot != bot else { return }
        proposedBrowserBot = bot
    }

    func cancelBrowserBot() { proposedBrowserBot = nil }

    /// Sends the confirmed choice over the person's route; nil when nothing changed.
    func confirmBrowserBot(_ target: String? = nil) async -> Move? {
        guard let to = target ?? proposedBrowserBot else { return nil }
        proposedBrowserBot = nil
        let from = status?.bot
        busy = true
        switchingBrowserBot = true
        defer {
            busy = false
            switchingBrowserBot = false
        }
        problem = nil; note = nil
        do {
            status = try await client().setBrowserBoxHolder(bot: to)
            note = "Browser bot updated."
            return Move(from: from, to: status?.bot)
        } catch BrowserBox.Failure.notOnServer {
            problem = Self.olderServer
        } catch {
            problem = error.localizedDescription
        }
        return nil
    }

    /// A bot whose name or mission mentions browser use, offered beside the picker; never chosen by itself.
    nonisolated static func suggestion(among bots: [Candidate], holder: String?) -> String? {
        guard !bots.contains(where: { $0.id == holder && mentionsBrowser($0) }) else { return nil }
        return bots.first { $0.id != holder && mentionsBrowser($0) }?.id
    }

    private nonisolated static func mentionsBrowser(_ bot: Candidate) -> Bool {
        ([bot.name] + [bot.mission].compactMap { $0 }).contains { $0.range(of: "browser", options: .caseInsensitive) != nil }
    }

    private func send(on: Bool, approvedDaemon: String?) async {
        busy = true
        defer { busy = false }
        // What this says replaces what an earlier setup said.
        installRefusal = nil; settledJob = status?.installJob; justSetUp = false
        do {
            status = try await client().setBrowserBox(enabled: on, approvedDaemon: approvedDaemon)
            note = on ? Self.turnedOn : Self.turnedOff
        } catch BrowserBox.Failure.notOnServer {
            hidden = true
            problem = Self.olderServer
        } catch HerdrClient.Failure.http(409, let why) where on && approvedDaemon == nil && BrowserBox.isRootfulRefusal(why) {
            await load()
            if let status, status.rootful {
                askRootful(status)
            } else if problem == nil {
                problem = BrowserBox.inAppWords(why)
            }
        } catch {
            problem = BrowserBox.inAppWords(error.localizedDescription)
        }
    }
}

extension View {
    /// The question before turning the box on over rootful Docker.
    func browserBoxRootfulQuestion(_ model: BrowserBoxSwitch) -> some View {
        confirmationDialog("Turn on the Browser Box?",
                           isPresented: Binding(get: { model.confirmingRootful }, set: { model.confirmingRootful = $0 })) {
            Button("Turn On") { Task { await model.confirmRootful() } }
            Button("Cancel", role: .cancel) { model.cancelRootful() }
        } message: {
            Text(model.rootfulMessage)
        }
    }
}

/// What the switch is doing, or said, under its control: progress, the server's refusal (inline), or what happens next.
struct BrowserBoxSwitchNotes: View {
    @ObservedObject var model: BrowserBoxSwitch
    var body: some View {
        if model.busy, !model.startingInstall {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text(model.switchingBrowserBot
                     ? "Changing browser bot…"
                     : (model.status?.enabled == true ? "Turning off and stopping running boxes…" : "Turning on… Getting the box’s image ready can take a few minutes."))
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        if let problem = model.problem {
            Text(problem).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                .accessibilityIdentifier("browserBox.switch.problem")
        }
        if let note = model.note {
            Text(note).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Settings → Servers: the Browser Box row (On/Off, the runtime found, what to install when none was).
struct BrowserBoxServerBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @StateObject private var model = BrowserBoxSwitch()

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.hidden {
                SettingsSectionCard(title: "Browser Box", subtitle: BrowserBoxSwitch.olderServer) { EmptyView() }
                    .padding(.top, SettingsMetrics.sectionSpacing)
            } else if let status = model.status {
                SettingsSectionCard(title: "Browser Box") {
                    VStack(alignment: .leading, spacing: 10) {
                        SettingSwitch(title: "Browser Box", detail: detail(status),
                                      isOn: Binding(get: { status.enabled }, set: { on in Task { await model.turn(on: on) } }))
                            .disabled(model.busy || model.checking || model.prepping || model.installing
                                      || (!status.enabled && !status.canTurnOn && !status.installsItself))
                        if status.enabled, status.installsItself, !model.settingUp, model.installFailure == nil {
                            HStack(spacing: 8) {
                                Label("The browser can’t start until it is set up again.", systemImage: "exclamationmark.triangle.fill")
                                    .font(.callout).foregroundStyle(.orange)
                                Spacer(minLength: 6)
                                Button("Set up again…") { model.askInstall() }
                                    .controlSize(.small)
                                    .disabled(model.busy || model.checking || model.prepping)
                            }
                        }
                        if BrowserBoxSwitch.showsDiagnostics(for: status) {
                            diagnosticSection(status)
                        }
                        if let data = status.workspaceData, status.legacyRecovery {
                            Text("Workspace data directory for recovery: \(data)")
                                .font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                        }
                        if let data = status.workspaceData, !status.enabled, !status.legacyRecovery, !status.installsItself, !model.installing {
                            DisclosureGroup("Choose a Docker context on the server") {
                                VStack(alignment: .leading, spacing: 8) {
                                    Text("As the account running this server, set SWARMHUB_DATA_DIR to \(data) and run swarmhub-herdr service browser enable --docker-context NAME. Then refresh this status.")
                                        .font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                                    Button("Refresh Browser Box status") { Task { await model.load() } }
                                        .buttonStyle(.appleSecondary)
                                        .controlSize(.small)
                                        .disabled(model.busy)
                                }
                                .padding(.top, 6)
                            }
                        }
                        BrowserBoxSetup(model: model, server: server, store: store, besideSwitch: true)
                        BrowserBotPicker(server: server, model: model)
                        BrowserBoxSwitchNotes(model: model)
                    }
                }
                .padding(.top, SettingsMetrics.sectionSpacing)
            } else if let problem = model.problem {
                SettingsSectionCard(title: "Browser Box") {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(problem).font(.callout).foregroundStyle(AppColor.caution)
                        Button("Retry") { Task { await model.load() } }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                    }
                }
                .padding(.top, SettingsMetrics.sectionSpacing)
            }
        }
        .browserBoxRootfulQuestion(model)
        .browserBoxInstall(model, on: server, in: store)
        .confirmationDialog(prepConfirmTitle(model.confirmingPrep?.diagnosis),
                            isPresented: Binding(get: { model.confirmingPrep != nil }, set: { if !$0 { model.cancelPrep() } })) {
            Button(prepButtonTitle(model.confirmingPrep?.diagnosis ?? .permissionDenied) ?? "Continue") {
                let approved = model.confirmingPrep
                Task { await model.confirmPrep(approved) }
            }
            Button("Cancel", role: .cancel) { model.cancelPrep() }
        } message: {
            let account = model.confirmingPrep?.user ?? "the workspace user"
            Text("Granting \(account) access to Docker’s daemon socket or adding it to the docker group gives that account root-equivalent access on \(server.name). Continue?")
        }
        .task(id: server.id) {
            guard store.launchWorkEnabled else { return }
            configureModel()
            await model.load()
        }
    }

    private func configureModel() {
        let store = self.store
        let server = self.server
        model.client = { try store.herdrClient(for: server) }
        model.installPlace = BrowserBoxSwitch.installPlace(for: server)
        if server.kind == .ssh {
            model.prepareDocker = { status in
                try await store.prepareBrowserBoxDocker(on: server, status: status)
            }
        } else {
            model.prepareDocker = nil
        }
    }

    private func prepConfirmTitle(_ diagnosis: HerdrClient.BrowserBoxServer.Diagnosis?) -> String {
        switch diagnosis {
        case .notInstalled: "Install Docker and grant workspace access?"
        default: "Grant Docker socket access?"
        }
    }

    @ViewBuilder private func diagnosticSection(_ status: HerdrClient.BrowserBoxServer) -> some View {
        switch status.diagnosis {
        case .ready:
            EmptyView()
        case .rootfulConsentRequired:
            HStack(spacing: 8) {
                Label("Rootful Docker detected — enabling requires confirmation.", systemImage: "info.circle")
                    .font(.callout).foregroundStyle(.secondary)
                Spacer(minLength: 6)
                Button("Enable Browser Box…") { Task { await model.turn(on: true) } }
                    .controlSize(.small)
                    .disabled(model.busy || model.checking || model.prepping)
            }
        case .permissionDenied, .daemonNotRunning, .notInstalled, .unsupportedRuntime, .unavailable:
            VStack(alignment: .leading, spacing: 8) {
                Label(diagnosticTitle(status.diagnosis), systemImage: "exclamationmark.triangle.fill")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.orange)
                if let advice = status.installAdvice, status.diagnosis == .notInstalled {
                    Text(advice).font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                } else if let why = status.isolationProblem {
                    Text(BrowserBox.inAppWords(why)).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                }
                let manualCommand = HerdrRemoteSetup.manualDockerPrepCommand(for: status.diagnosis, socketPath: status.socket, workspaceUser: status.user, serverKind: server.kind)
                if let command = manualCommand {
                    Text(command)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(8)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                }
                HStack(spacing: 8) {
                    if let prepTitle = prepButtonTitle(status.diagnosis), model.prepareDocker != nil,
                       HerdrRemoteSetup.dockerPrepScript(for: status.diagnosis, socketPath: status.socket, workspaceUser: status.user) != nil {
                        Button(model.prepping ? "Preparing…" : prepTitle) { Task { await model.requestPrep() } }
                            .buttonStyle(.appleProminent)
                            .controlSize(.small)
                            .disabled(model.busy || model.checking || model.prepping)
                    }
                    if let command = manualCommand {
                        Button("Copy command") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(command, forType: .string)
                        }
                        .controlSize(.small)
                    }
                    Button(model.checking ? "Checking…" : "Check again") { Task { await model.refreshStatus() } }
                        .controlSize(.small)
                        .disabled(model.busy || model.checking || model.prepping)
                    if model.checking || model.prepping {
                        ProgressView().controlSize(.small)
                    }
                }
            }
            .appleCard(padding: 10)
        }
    }

    private func diagnosticTitle(_ diagnosis: HerdrClient.BrowserBoxServer.Diagnosis) -> String {
        switch diagnosis {
        case .permissionDenied: "Docker socket permission denied"
        case .daemonNotRunning: "Docker daemon is not running"
        case .notInstalled: "Docker is not installed"
        case .unsupportedRuntime: "Unsupported container runtime"
        case .unavailable: "Docker daemon did not answer"
        case .rootfulConsentRequired: "Rootful Docker requires confirmation"
        case .ready: "Docker is ready"
        }
    }

    private func prepButtonTitle(_ diagnosis: HerdrClient.BrowserBoxServer.Diagnosis) -> String? {
        switch diagnosis {
        case .permissionDenied: "Grant Docker access"
        case .daemonNotRunning: "Start Docker"
        case .notInstalled: "Install Docker"
        default: nil
        }
    }

    private func detail(_ status: HerdrClient.BrowserBoxServer) -> String {
        let what = "A private Chrome for one bot on \(server.name), the browser bot; the others hand it browser work. Watch it or take over in its Desktop tab."
        // What SwarmHub set up by itself is not named: the person never chose it.
        if status.installJob != nil { return what }
        if status.installsItself { return what + " Turning it on also sets up what it needs." }
        guard let runtime = status.runtimeLabel else { return what + " No container runtime was found on this server." }
        return what + " Runs on \(runtime)."
    }
}

/// Settings → Servers → Browser Box: "Browser bot", the one bot on the server that holds the browser. The main bot by
/// default; a bot whose name or mission mentions browser use is suggested, never chosen by itself. A change asks first,
/// then goes over the person's route and closes the old holder's box window.
struct BrowserBotPicker: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismissWindow) private var dismissWindow
    let server: HerdrServer
    @ObservedObject var model: BrowserBoxSwitch

    var body: some View {
        let bots = store.herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }
        if case .bot(let holder)? = model.status?.holder, !bots.isEmpty {
            let candidates = bots.map { BrowserBoxSwitch.Candidate(id: $0.id.uuidString.lowercased(), name: $0.name, mission: store.herdrMissions[$0.id]?.objective) }
            VStack(alignment: .leading, spacing: 4) {
                Picker("Browser bot", selection: Binding(get: { holder ?? "" }, set: { model.propose(bot: $0) })) {
                    if holder == nil { Text(BrowserBoxSwitch.nobodyChosen).tag("") }
                    ForEach(bots) { bot in
                        Text(store.createsHerdrBots(bot) ? "\(bot.name) (main bot)" : bot.name).tag(bot.id.uuidString.lowercased())
                    }
                }
                .disabled(model.busy)
                .accessibilityIdentifier("browserBox.browserBot")
                if let suggested = BrowserBoxSwitch.suggestion(among: candidates, holder: holder),
                   let bot = bots.first(where: { $0.id.uuidString.lowercased() == suggested }) {
                    Button("Suggested: \(bot.name) mentions browser use") { model.propose(bot: suggested) }
                        .buttonStyle(.link).font(.callout)
                }
                Text("Only this bot uses the browser; every other bot hands browser work to it.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            .confirmationDialog("Change the browser bot?", isPresented: Binding(get: { model.proposedBrowserBot != nil },
                                                                              set: { if !$0 { model.cancelBrowserBot() } })) {
                Button("Change") {
                    let target = model.proposedBrowserBot
                    Task { await confirm(target: target, bots: bots) }
                }
                Button("Cancel", role: .cancel) { model.cancelBrowserBot() }
            } message: {
                let name = bots.first { $0.id.uuidString.lowercased() == model.proposedBrowserBot }?.name ?? "this bot"
                Text("\(name) will hold the Browser Box and the other bots will hand browser work to it. The current browser bot’s Browser Box window closes.")
            }
        }
    }

    private func confirm(target: String?, bots: [Bot]) async {
        guard let move = await model.confirmBrowserBot(target) else { return }
        store.browserBoxBots[server.id] = .bot(move.to)
        store.browserBoxHolderReads[server.id] = .now
        if let old = bots.first(where: { $0.id.uuidString.lowercased() == move.from }) {
            dismissWindow(value: BrowserBoxWindowRequest(server: server, bot: old.id, botName: old.name))
        }
    }
}

/// A bot's Desktop tab while the box is off on its server: the server's own setup with one click, or "Turn on…" in
/// place of the terminal command. The tab owns the switch, so what it said stays once the tab shows the box.
struct BrowserBoxTurnOn: View {
    @ObservedObject var model: BrowserBoxSwitch
    let server: HerdrServer
    let store: AppStore

    /// The shared setup has something to show; otherwise nothing is missing, or the server is older.
    static func showsSetup(_ model: BrowserBoxSwitch) -> Bool {
        model.offersSetup || model.settingUp || model.installFailure != nil
    }

    var body: some View {
        let setup = Self.showsSetup(model)
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                Image(systemName: "globe").font(.title3).foregroundStyle(.secondary).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(setup ? BrowserBoxSwitch.setupTitle : "Browser Box is off").font(.callout.weight(.semibold))
                    Text("Turn it on to give this bot its own isolated Chrome with live viewing and takeover.").font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            if setup {
                BrowserBoxSetup(model: model, server: server, store: store)
            } else {
                Button("Turn on…") { Task { await model.turn(on: true) } }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                    .disabled(model.busy)
            }
        }
        .appleCard(padding: 12)
    }
}
