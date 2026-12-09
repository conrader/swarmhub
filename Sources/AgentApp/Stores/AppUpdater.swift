import Combine
import Foundation
import Sparkle

/// What the app shows about updates outside Settings (the sidebar's line): one shared instance, so a view needs
/// nothing in its environment to read it.
@MainActor final class UpdateNotice: ObservableObject {
    static let shared = UpdateNotice()
    /// The version of the app a check found and the person has neither installed nor skipped.
    @Published var appVersion: String?
    @Published var manualCheckQueued = false
    /// How many servers have a workspace update ready, or need one by hand.
    @Published var serversBehind = 0

    var sidebarDetail: String? {
        if manualCheckQueued { return "Open Software Update" }
        var parts: [String] = []
        if let appVersion { parts.append("\(AppConstants.name) \(appVersion)") }
        if serversBehind > 0 { parts.append(serversBehind == 1 ? "1 server" : "\(serversBehind) servers") }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// "SwarmHub 0.7.1 is available", "2 server updates", or nil when there is nothing to say.
    var line: String? {
        if manualCheckQueued { return "Update check queued" }
        if let appVersion { return serversBehind > 0 ? "Updates are available" : "\(AppConstants.name) \(appVersion) is available" }
        if serversBehind > 0 { return serversBehind == 1 ? "A server update is available" : "\(serversBehind) server updates are available" }
        return nil
    }
}

/// One updater for the lifetime of the app, shared by Settings and the application menu.
///
/// Scheduled checks are quiet: Sparkle looks once a day in the background, and what it finds shows as a line in the
/// sidebar and in Settings → Software Update instead of a window over the person's work. The application menu's
/// "Check for Updates…" opens Sparkle's own window with release notes and Install. Settings → Software Update's
/// "Update All" / "Update Now" runs a one-click install through `AppUpdaterUserDriver`, which downloads and verifies
/// in parallel with workspace updates and relaunches automatically once workspace updates finish. Every archive is
/// checked against the EdDSA key in Info.plist before it is unpacked.
@MainActor final class AppUpdater: ObservableObject {
    enum InstallPhase: Equatable, Sendable {
        case idle
        case checking
        case downloading(received: Int64, expected: Int64?)
        case extracting(progress: Double)
        case waitingForWorkspace
        case installing

        var statusSentence: String? {
            switch self {
            case .idle: return nil
            case .checking: return "Preparing update…"
            case .downloading(let received, let expected):
                if let expected, expected > 0 {
                    let percent = min(100, max(0, Int((Double(received) / Double(expected) * 100).rounded())))
                    return "Downloading update (\(percent)%)…"
                }
                return "Downloading update…"
            case .extracting(let progress):
                let percent = min(100, max(0, Int((progress * 100).rounded())))
                return percent > 0 ? "Verifying and preparing update (\(percent)%)…" : "Verifying and preparing update…"
            case .waitingForWorkspace:
                return "Update ready. Waiting for workspace update to finish before relaunching…"
            case .installing:
                return "Installing update and relaunching…"
            }
        }
    }

    enum OneClickOutcome: Equatable, Sendable {
        case launchedRelaunch
        case abortedByWorkspace
        case noUpdate
        case fallbackToInteractive
        case failed(String?)
    }

    /// Coordinates when a one-click client install may reply `.install` to relaunch.
    /// Starts unresolved while workspace updates run; resolves to `.proceed` (install & relaunch)
    /// or `.abort` (cancel/dismiss without relaunching so the user stays on the workspace error).
    @MainActor final class RelaunchGate {
        enum Decision: Equatable, Sendable { case proceed, abort }
        private(set) var decision: Decision?
        private var waiters: [(Decision) -> Void] = []

        init(initialDecision: Decision? = nil) {
            self.decision = initialDecision
        }

        func resolve(_ decision: Decision) {
            guard self.decision == nil else { return }
            self.decision = decision
            let callbacks = waiters
            waiters.removeAll()
            callbacks.forEach { $0(decision) }
        }

        func whenResolved(_ handler: @escaping (Decision) -> Void) {
            if let decision {
                handler(decision)
            } else {
                waiters.append(handler)
            }
        }
    }

    @Published private(set) var manualCheckQueued = false
    let automaticInstallPreferenceAvailable: Bool

    @Published private(set) var canCheckForUpdates = false
    @Published private(set) var automaticallyChecksForUpdates = false
    @Published private(set) var automaticallyDownloadsUpdates = false
    @Published private(set) var allowsAutomaticUpdates = false
    @Published private(set) var unavailableReason: String?
    /// A check without a window is running (`checkQuietly`).
    @Published private(set) var isChecking = false
    /// Active phase of a one-click install from Settings → Software Update.
    @Published private(set) var installPhase: InstallPhase = .idle
    @Published private(set) var lastCheck: Date?
    /// The version a check found; nil when the app is the newest, or nothing has been checked.
    @Published private(set) var available: String?
    /// Why the last update check could not finish, in Sparkle's words.
    @Published private(set) var problem: String?
    /// Why the last one-click install could not finish, in Sparkle's words.
    @Published private(set) var installProblem: String?

    var isInstalling: Bool { installPhase != .idle }
    var canAutoInstall: Bool { oneClickInstallOverride != nil || (unavailableReason == nil && sparkleUpdater != nil) }

    /// Test hooks (always nil in production).
    var checkWaitOverride: (@MainActor () async -> Void)?
    var oneClickInstallOverride: (@MainActor (RelaunchGate) async -> OneClickOutcome)?

    private var sparkleUpdater: SPUUpdater?
    private var userDriver: AppUpdaterUserDriver?
    private var events: UpdaterEvents?
    private var pendingManualCheck: AnyCancellable?
    private var pendingManualCheckTimeout: Task<Void, Never>?
    private var pendingOneClickReady: AnyCancellable?
    private var pendingOneClickReadyTimeout: Task<Void, Never>?
    private var checkWaiters: [CheckedContinuation<Void, Never>] = []

    init(bundle: Bundle = .main, environment: [String: String] = ProcessInfo.processInfo.environment, arguments: [String] = CommandLine.arguments) {
        automaticInstallPreferenceAvailable = (bundle.object(forInfoDictionaryKey: "SUAllowsAutomaticUpdates") as? Bool) != false
        unavailableReason = UpdateConfiguration.unavailableReason(bundleURL: bundle.bundleURL,
            info: bundle.infoDictionary ?? [:], environment: environment, arguments: arguments)
        guard unavailableReason == nil else { return }

        let events = UpdaterEvents()
        let standardDriver = SPUStandardUserDriver(hostBundle: bundle, delegate: events)
        let driver = AppUpdaterUserDriver(standard: standardDriver)
        let updater = SPUUpdater(hostBundle: bundle, applicationBundle: bundle, userDriver: driver, delegate: events)
        events.owner = self
        do {
            try updater.start()
            self.sparkleUpdater = updater
            self.userDriver = driver
            self.events = events
            observeSparkleUpdater(updater)
            // A rehearsal does not wait a day for the scheduled check.
            if environment["SWARMHUB_UPDATE_CHECK_ON_LAUNCH"] == "1" { updater.checkForUpdatesInBackground() }
        } catch {
            unavailableReason = "Automatic updates could not start: \(error.localizedDescription)"
        }
    }

    func observeSparkleUpdater(_ updater: SPUUpdater) {
        lastCheck = updater.lastUpdateCheckDate
        updater.publisher(for: \.canCheckForUpdates).assign(to: &$canCheckForUpdates)
        updater.publisher(for: \.automaticallyChecksForUpdates).assign(to: &$automaticallyChecksForUpdates)
        updater.publisher(for: \.automaticallyDownloadsUpdates).assign(to: &$automaticallyDownloadsUpdates)
        updater.publisher(for: \.allowsAutomaticUpdates).assign(to: &$allowsAutomaticUpdates)
    }

    /// Sparkle's own window: the release notes, Install, and its progress. Also brings a found update into view.
    /// Used by the application menu's "Check for Updates…" so interactive inspection remains available.
    func checkForUpdates() {
        guard let sparkle = sparkleUpdater, !isInstalling else { return }
        if sparkle.canCheckForUpdates {
            clearQueuedCheck()
            isChecking = true; problem = nil; installProblem = nil
            sparkle.checkForUpdates()
        } else {
            queueManualCheck(readiness: $canCheckForUpdates.eraseToAnyPublisher(),
                             isReady: { [weak sparkle] in sparkle?.canCheckForUpdates == true },
                             start: { [weak self] in self?.checkForUpdates() })
        }
    }

    func queueManualCheck(readiness: AnyPublisher<Bool, Never>, timeout: Duration = .seconds(60),
                          isReady: @escaping () -> Bool, start: @escaping () -> Void) {
        guard pendingManualCheck == nil else { return }
        manualCheckQueued = true
        UpdateNotice.shared.manualCheckQueued = true
        problem = nil; installProblem = nil
        // Sparkle can briefly report ready before starting another phase of the same check.
        pendingManualCheck = readiness.receive(on: DispatchQueue.main)
            .filter { $0 && isReady() }.first()
            .sink { [weak self] _ in
                guard let self, self.manualCheckQueued else { return }
                self.clearQueuedCheck()
                start()
            }
        pendingManualCheckTimeout = Task { [weak self] in
            do { try await Task.sleep(for: timeout) } catch { return }
            guard let self, self.manualCheckQueued else { return }
            self.clearQueuedCheck()
            self.problem = "The updater stayed busy. Try checking for updates again."
        }
    }

    private func clearQueuedCheck() {
        pendingManualCheck = nil
        pendingManualCheckTimeout?.cancel()
        pendingManualCheckTimeout = nil
        manualCheckQueued = false
        UpdateNotice.shared.manualCheckQueued = false
    }

    private func clearPendingOneClickReadiness() {
        pendingOneClickReady = nil
        pendingOneClickReadyTimeout?.cancel()
        pendingOneClickReadyTimeout = nil
    }

    /// Asks the feed without opening a window; `available`, `lastCheck` and `problem` say what came of it.
    func checkQuietly() {
        guard let updater = sparkleUpdater, !isInstalling, updater.canCheckForUpdates, !updater.sessionInProgress, !isChecking else { return }
        isChecking = true; problem = nil; installProblem = nil
        updater.checkForUpdateInformation()
    }

    /// Awaits any in-flight Sparkle quiet/background check so "Update All" never misses a client update due to timing.
    func waitForCurrentCheck() async {
        if let override = checkWaitOverride {
            await override()
            return
        }
        let backgroundCheckInFlight = sparkleUpdater?.sessionInProgress == true
            && available == nil
            && userDriver?.hasPendingScheduledOffer != true
        guard isChecking || backgroundCheckInFlight else { return }
        await withCheckedContinuation { continuation in
            checkWaiters.append(continuation)
        }
    }

    /// Starts an unattended one-click Sparkle update that downloads & extracts immediately without modal prompts,
    /// holds at `showReadyToInstallAndRelaunch` (or `.installing` stage) until `gate` resolves, and replies
    /// `.install` automatically on `.proceed` or cancels/dismisses cleanly on `.abort`.
    @discardableResult
    func installUpdateNow(gate: RelaunchGate = RelaunchGate(initialDecision: .proceed)) async -> OneClickOutcome {
        guard !isInstalling else { return .failed(nil) }
        if let override = oneClickInstallOverride {
            let savedAvailable = available
            problem = nil
            installProblem = nil
            installPhase = .checking
            let outcome = await override(gate)
            installPhase = .idle
            switch outcome {
            case .abortedByWorkspace:
                if let savedAvailable {
                    available = savedAvailable
                    UpdateNotice.shared.appVersion = savedAvailable
                }
            case .failed(let message):
                if let savedAvailable, available == nil {
                    available = savedAvailable
                    UpdateNotice.shared.appVersion = savedAvailable
                }
                installProblem = message
            case .noUpdate:
                noUpdate()
            case .launchedRelaunch, .fallbackToInteractive:
                break
            }
            return outcome
        }
        guard let sparkle = sparkleUpdater, let driver = userDriver, unavailableReason == nil else {
            return .failed(unavailableReason)
        }
        clearQueuedCheck()
        problem = nil
        installProblem = nil
        let savedAvailable = available
        installPhase = .checking

        return await withCheckedContinuation { continuation in
            let session = AppUpdaterUserDriver.OneClickSession(
                gate: gate,
                initialVersion: savedAvailable,
                onPhase: { [weak self] phase in self?.installPhase = phase },
                onFoundVersion: { [weak self] version in self?.found(version) },
                onComplete: { [weak self] outcome, rememberedVersion in
                    self?.clearPendingOneClickReadiness()
                    self?.installPhase = .idle
                    self?.isChecking = false
                    switch outcome {
                    case .abortedByWorkspace:
                        if let version = rememberedVersion ?? savedAvailable {
                            self?.available = version
                            UpdateNotice.shared.appVersion = version
                        }
                        self?.problem = nil
                        self?.installProblem = nil
                    case .failed(let message):
                        if let version = rememberedVersion ?? savedAvailable, self?.available == nil {
                            self?.available = version
                            UpdateNotice.shared.appVersion = version
                        }
                        self?.installProblem = message
                    case .noUpdate:
                        self?.noUpdate()
                    case .launchedRelaunch, .fallbackToInteractive:
                        self?.installProblem = nil
                    }
                    continuation.resume(returning: outcome)
                }
            )

            let tookOverScheduled = driver.beginOneClick(session)
            if tookOverScheduled { return }

            if gate.decision == .abort {
                driver.finishActiveOneClick(.abortedByWorkspace)
                return
            }

            if sparkle.canCheckForUpdates {
                sparkle.checkForUpdates()
            } else {
                // Sparkle can briefly report `canCheckForUpdates == false` right as a quiet check winds down.
                gate.whenResolved { [weak self, weak driver, weak session] decision in
                    guard decision == .abort, let self, let driver, let session, !session.finished, self.pendingOneClickReady != nil else { return }
                    self.clearPendingOneClickReadiness()
                    driver.finishActiveOneClick(.abortedByWorkspace)
                }
                pendingOneClickReady = $canCheckForUpdates.receive(on: DispatchQueue.main)
                    .filter { [weak sparkle] ready in ready && sparkle?.canCheckForUpdates == true }
                    .first()
                    .sink { [weak self, weak sparkle, weak session] _ in
                        guard let self, let sparkle, let session, !session.finished else { return }
                        self.clearPendingOneClickReadiness()
                        if session.gate.decision == .abort {
                            self.userDriver?.finishActiveOneClick(.abortedByWorkspace)
                            return
                        }
                        sparkle.checkForUpdates()
                    }
                pendingOneClickReadyTimeout = Task { [weak self, weak session] in
                    do { try await Task.sleep(for: .seconds(15)) } catch { return }
                    guard let self, let session, !session.finished else { return }
                    self.clearPendingOneClickReadiness()
                    self.userDriver?.finishActiveOneClick(.failed("The updater stayed busy. Try updating again."))
                }
            }
        }
    }

    /// Test helper to configure observable updater state without a signed `.app` bundle.
    func setTestState(available: String? = nil, isChecking: Bool = false, lastCheck: Date? = nil,
                      problem: String? = nil, installProblem: String? = nil,
                      unavailableReason: String? = nil, installPhase: InstallPhase = .idle) {
        self.available = available
        self.isChecking = isChecking
        self.lastCheck = lastCheck
        self.problem = problem
        self.installProblem = installProblem
        self.unavailableReason = unavailableReason
        self.installPhase = installPhase
        if !isChecking { resumeCheckWaiters() }
    }

    // Sparkle persists these preferences; do not replace them with app-owned defaults on launch.
    func setAutomaticallyChecksForUpdates(_ enabled: Bool) {
        sparkleUpdater?.automaticallyChecksForUpdates = enabled
    }

    func setAutomaticallyDownloadsUpdates(_ enabled: Bool) {
        guard automaticInstallPreferenceAvailable, let updater = sparkleUpdater else { return }
        if enabled, !updater.automaticallyChecksForUpdates { updater.automaticallyChecksForUpdates = true }
        updater.automaticallyDownloadsUpdates = enabled
    }

    // MARK: What Sparkle reports (`UpdaterEvents`)

    private func resumeCheckWaiters() {
        guard !checkWaiters.isEmpty else { return }
        let waiters = checkWaiters
        checkWaiters.removeAll()
        waiters.forEach { $0.resume() }
    }

    fileprivate func found(_ version: String) {
        lastCheck = .now; problem = nil; installProblem = nil
        available = version; UpdateNotice.shared.appVersion = version
        resumeCheckWaiters()
    }
    fileprivate func foundNone() { available = nil; UpdateNotice.shared.appVersion = nil }
    fileprivate func noUpdate() { lastCheck = .now; problem = nil; installProblem = nil; foundNone(); resumeCheckWaiters() }
    fileprivate func finished(_ failure: String?) {
        isChecking = false
        if let driver = userDriver, driver.hasActiveOneClick {
            driver.handleCycleFinished(failure: failure)
        } else {
            problem = failure
            if failure != nil { installProblem = nil; foundNone() }
        }
        resumeCheckWaiters()
    }
}

extension AppUpdater {
    /// Posted on the main thread just before Sparkle quits SwarmHub to relaunch into an update.
    nonisolated static let willRelaunchNotification = Notification.Name("SwarmHubUpdaterWillRelaunch")
}

/// Sparkle `SPUUserDriver` wrapper: forwards normal interactive menu checks and gentle scheduled reminders
/// to `SPUStandardUserDriver`, while running one-click Settings updates without modal hurdles and holding
/// relaunch at `RelaunchGate` until workspace updates complete.
@MainActor final class AppUpdaterUserDriver: NSObject, SPUUserDriver {
    @MainActor final class OneClickSession {
        let gate: AppUpdater.RelaunchGate
        var targetVersion: String?
        let onPhase: (AppUpdater.InstallPhase) -> Void
        let onFoundVersion: (String) -> Void
        private let onComplete: (AppUpdater.OneClickOutcome, String?) -> Void

        var cancellation: (() -> Void)?
        var pendingRelaunchReply: ((SPUUserUpdateChoice) -> Void)?
        var expectedBytes: Int64?
        var receivedBytes: Int64 = 0
        var repliedInstallAtRelaunch = false
        private(set) var finished = false

        init(gate: AppUpdater.RelaunchGate, initialVersion: String?,
             onPhase: @escaping (AppUpdater.InstallPhase) -> Void,
             onFoundVersion: @escaping (String) -> Void,
             onComplete: @escaping (AppUpdater.OneClickOutcome, String?) -> Void) {
            self.gate = gate
            self.targetVersion = initialVersion
            self.onPhase = onPhase
            self.onFoundVersion = onFoundVersion
            self.onComplete = onComplete
        }

        func finish(_ outcome: AppUpdater.OneClickOutcome) {
            guard !finished else { return }
            finished = true
            cancellation = nil
            pendingRelaunchReply = nil
            onComplete(outcome, targetVersion)
        }
    }

    struct PendingScheduledOffer {
        let id = UUID()
        let version: String
        let stage: SPUUserUpdateStage
        let isInformationOnly: Bool
        let reply: (SPUUserUpdateChoice) -> Void
    }

    private let standard: any SPUUserDriver
    private var oneClick: OneClickSession?
    private var pendingScheduled: PendingScheduledOffer?

    var hasActiveOneClick: Bool { oneClick != nil }
    var hasPendingScheduledOffer: Bool { pendingScheduled != nil }

    init(standard: any SPUUserDriver) {
        self.standard = standard
        super.init()
    }

    /// Activates a one-click install session. Returns `true` if it took over an already-pending gentle
    /// scheduled reminder (so the caller does not need to invoke `sparkle.checkForUpdates()`).
    @discardableResult
    func beginOneClick(_ session: OneClickSession) -> Bool {
        oneClick = session
        session.gate.whenResolved { [weak self, weak session] decision in
            guard let self, let session, self.oneClick === session, !session.finished else { return }
            self.handleGateDecision(decision, session: session)
        }
        if let scheduled = pendingScheduled {
            if scheduled.isInformationOnly {
                finishActiveOneClick(.fallbackToInteractive)
                standard.showUpdateInFocus?()
                return true
            }
            pendingScheduled = nil
            standard.dismissUpdateInstallation()
            handleOneClickFound(version: scheduled.version, stage: scheduled.stage,
                                isInformationOnly: false,
                                reply: scheduled.reply, fallbackToStandard: nil)
            return true
        }
        return false
    }

    func finishActiveOneClick(_ outcome: AppUpdater.OneClickOutcome) {
        guard let session = oneClick else { return }
        oneClick = nil
        session.finish(outcome)
    }

    func handleCycleFinished(failure: String?) {
        guard let session = oneClick else { return }
        oneClick = nil
        if session.gate.decision == .abort {
            session.finish(.abortedByWorkspace)
        } else if let failure {
            session.finish(.failed(failure))
        } else if session.repliedInstallAtRelaunch {
            session.finish(.launchedRelaunch)
        } else {
            session.finish(.noUpdate)
        }
    }

    private func handleGateDecision(_ decision: AppUpdater.RelaunchGate.Decision, session: OneClickSession) {
        switch decision {
        case .proceed:
            if let reply = session.pendingRelaunchReply {
                session.pendingRelaunchReply = nil
                session.repliedInstallAtRelaunch = true
                session.onPhase(.installing)
                reply(.install)
            }
        case .abort:
            if let reply = session.pendingRelaunchReply {
                session.pendingRelaunchReply = nil
                reply(.dismiss)
                finishActiveOneClick(.abortedByWorkspace)
            } else if let cancel = session.cancellation {
                session.cancellation = nil
                cancel()
            }
        }
    }

    private func handleOneClickFound(version: String, stage: SPUUserUpdateStage, isInformationOnly: Bool,
                                     reply: @escaping (SPUUserUpdateChoice) -> Void,
                                     fallbackToStandard: (() -> Void)?) {
        guard let session = oneClick else {
            fallbackToStandard?()
            return
        }
        if isInformationOnly {
            // Sparkle forbids `.install` for information-only updates; hand off to the standard UI.
            finishActiveOneClick(.fallbackToInteractive)
            fallbackToStandard?()
            return
        }
        session.targetVersion = version
        session.onFoundVersion(version)

        if session.gate.decision == .abort {
            reply(.dismiss)
            finishActiveOneClick(.abortedByWorkspace)
            return
        }

        switch stage {
        case .installing:
            // In `.installing` stage, replying `.install` quits and relaunches immediately, so route through the gate.
            gateRelaunch(reply: reply, session: session)
        case .downloaded:
            session.onPhase(.extracting(progress: 0))
            reply(.install)
        case .notDownloaded:
            session.onPhase(.downloading(received: 0, expected: nil))
            reply(.install)
        @unknown default:
            session.onPhase(.downloading(received: 0, expected: nil))
            reply(.install)
        }
    }

    private func gateRelaunch(reply: @escaping (SPUUserUpdateChoice) -> Void, session: OneClickSession) {
        if let decision = session.gate.decision {
            switch decision {
            case .proceed:
                session.repliedInstallAtRelaunch = true
                session.onPhase(.installing)
                reply(.install)
            case .abort:
                reply(.dismiss)
                finishActiveOneClick(.abortedByWorkspace)
            }
        } else {
            session.pendingRelaunchReply = reply
            session.onPhase(.waitingForWorkspace)
        }
    }

    private func makeOnceReply(_ reply: @escaping (SPUUserUpdateChoice) -> Void) -> (SPUUserUpdateChoice) -> Void {
        var replied = false
        return { choice in
            guard !replied else { return }
            replied = true
            reply(choice)
        }
    }

    // MARK: SPUUserDriver

    func show(_ request: SPUUpdatePermissionRequest, reply: @escaping (SUUpdatePermissionResponse) -> Void) {
        standard.show(request, reply: reply)
    }

    func showUserInitiatedUpdateCheck(cancellation: @escaping () -> Void) {
        if let session = oneClick {
            if session.gate.decision == .abort {
                cancellation()
                return
            }
            session.cancellation = cancellation
            session.onPhase(.checking)
            return
        }
        standard.showUserInitiatedUpdateCheck(cancellation: cancellation)
    }

    func showUpdateFound(with appcastItem: SUAppcastItem, state: SPUUserUpdateState, reply: @escaping (SPUUserUpdateChoice) -> Void) {
        handleUpdateFound(
            version: appcastItem.displayVersionString,
            stage: state.stage,
            userInitiated: state.userInitiated,
            isInformationOnly: appcastItem.isInformationOnlyUpdate,
            reply: reply
        ) { [standard] forwardedReply in
            standard.showUpdateFound(with: appcastItem, state: state, reply: forwardedReply)
        }
    }

    /// Extracted from `showUpdateFound(with:state:reply:)` so takeover and reply-guarding behavior
    /// can be tested without instantiating Sparkle's unavailable-init `SPUUserUpdateState`.
    func handleUpdateFound(
        version: String,
        stage: SPUUserUpdateStage,
        userInitiated: Bool,
        isInformationOnly: Bool,
        reply: @escaping (SPUUserUpdateChoice) -> Void,
        forwardToStandard: @escaping (@escaping (SPUUserUpdateChoice) -> Void) -> Void
    ) {
        let once = makeOnceReply(reply)
        if oneClick != nil {
            handleOneClickFound(version: version, stage: stage,
                                isInformationOnly: isInformationOnly, reply: once) {
                forwardToStandard(once)
            }
            return
        }
        if !userInitiated {
            let offer = PendingScheduledOffer(
                version: version,
                stage: stage,
                isInformationOnly: isInformationOnly,
                reply: once
            )
            pendingScheduled = offer
            forwardToStandard { [weak self] choice in
                guard let self, self.pendingScheduled?.id == offer.id else { return }
                self.pendingScheduled = nil
                once(choice)
            }
            return
        }
        forwardToStandard(once)
    }

    func showUpdateReleaseNotes(with downloadData: SPUDownloadData) {
        guard oneClick == nil else { return }
        standard.showUpdateReleaseNotes(with: downloadData)
    }

    func showUpdateReleaseNotesFailedToDownloadWithError(_ error: any Error) {
        guard oneClick == nil else { return }
        standard.showUpdateReleaseNotesFailedToDownloadWithError(error)
    }

    func showUpdateNotFoundWithError(_ error: any Error, acknowledgement: @escaping () -> Void) {
        if oneClick != nil {
            acknowledgement()
            finishActiveOneClick(.noUpdate)
            return
        }
        standard.showUpdateNotFoundWithError(error, acknowledgement: acknowledgement)
    }

    func showUpdaterError(_ error: any Error, acknowledgement: @escaping () -> Void) {
        if let session = oneClick {
            acknowledgement()
            if session.gate.decision == .abort {
                finishActiveOneClick(.abortedByWorkspace)
            } else {
                finishActiveOneClick(.failed(UpdateConfiguration.problem(from: error)))
            }
            return
        }
        standard.showUpdaterError(error, acknowledgement: acknowledgement)
    }

    func showDownloadInitiated(cancellation: @escaping () -> Void) {
        if let session = oneClick {
            if session.gate.decision == .abort {
                cancellation()
                return
            }
            session.cancellation = cancellation
            session.receivedBytes = 0
            session.expectedBytes = nil
            session.onPhase(.downloading(received: 0, expected: nil))
            return
        }
        standard.showDownloadInitiated(cancellation: cancellation)
    }

    func showDownloadDidReceiveExpectedContentLength(_ expectedContentLength: UInt64) {
        if let session = oneClick {
            session.expectedBytes = expectedContentLength > 0 ? Int64(clamping: expectedContentLength) : nil
            session.onPhase(.downloading(received: session.receivedBytes, expected: session.expectedBytes))
            return
        }
        standard.showDownloadDidReceiveExpectedContentLength(expectedContentLength)
    }

    func showDownloadDidReceiveData(ofLength length: UInt64) {
        if let session = oneClick {
            session.receivedBytes += Int64(clamping: length)
            session.onPhase(.downloading(received: session.receivedBytes, expected: session.expectedBytes))
            return
        }
        standard.showDownloadDidReceiveData(ofLength: length)
    }

    func showDownloadDidStartExtractingUpdate() {
        if let session = oneClick {
            // Per Sparkle docs, download cancellation is only valid before extraction begins.
            session.cancellation = nil
            session.onPhase(.extracting(progress: 0))
            return
        }
        standard.showDownloadDidStartExtractingUpdate()
    }

    func showExtractionReceivedProgress(_ progress: Double) {
        if let session = oneClick {
            session.onPhase(.extracting(progress: progress))
            return
        }
        standard.showExtractionReceivedProgress(progress)
    }

    func showReady(toInstallAndRelaunch reply: @escaping (SPUUserUpdateChoice) -> Void) {
        let once = makeOnceReply(reply)
        if let session = oneClick {
            session.cancellation = nil
            gateRelaunch(reply: once, session: session)
            return
        }
        standard.showReady(toInstallAndRelaunch: once)
    }

    func showInstallingUpdate(withApplicationTerminated applicationTerminated: Bool, retryTerminatingApplication: @escaping () -> Void) {
        if let session = oneClick {
            session.onPhase(.installing)
            return
        }
        standard.showInstallingUpdate(withApplicationTerminated: applicationTerminated, retryTerminatingApplication: retryTerminatingApplication)
    }

    func showUpdateInstalledAndRelaunched(_ relaunched: Bool, acknowledgement: @escaping () -> Void) {
        if oneClick != nil {
            acknowledgement()
            finishActiveOneClick(.launchedRelaunch)
            return
        }
        standard.showUpdateInstalledAndRelaunched(relaunched, acknowledgement: acknowledgement)
    }

    func dismissUpdateInstallation() {
        pendingScheduled = nil
        if let session = oneClick {
            oneClick = nil
            if session.gate.decision == .abort {
                session.finish(.abortedByWorkspace)
            } else if session.repliedInstallAtRelaunch {
                session.finish(.launchedRelaunch)
            } else {
                session.finish(.failed(nil))
            }
        }
        standard.dismissUpdateInstallation()
    }

    func showUpdateInFocus() {
        if oneClick != nil {
            if let scheduled = pendingScheduled {
                pendingScheduled = nil
                standard.dismissUpdateInstallation()
                handleOneClickFound(version: scheduled.version, stage: scheduled.stage,
                                    isInformationOnly: scheduled.isInformationOnly,
                                    reply: scheduled.reply, fallbackToStandard: nil)
            }
            return
        }
        standard.showUpdateInFocus?()
    }
}

/// Sparkle's delegate callbacks, passed on to the updater. Sparkle calls all of them on the main thread.
@MainActor private final class UpdaterEvents: NSObject, SPUUpdaterDelegate, @preconcurrency SPUStandardUserDriverDelegate {
    weak var owner: AppUpdater?

    func updater(_ updater: SPUUpdater, didFindValidUpdate item: SUAppcastItem) { owner?.found(item.displayVersionString) }
    func updaterDidNotFindUpdate(_ updater: SPUUpdater, error: any Error) { owner?.noUpdate() }
    /// Unsaved chats are written before the relaunch (`AppStore.watchForQuitWhileSaving`).
    func updaterWillRelaunchApplication(_ updater: SPUUpdater) {
        NotificationCenter.default.post(name: AppUpdater.willRelaunchNotification, object: nil)
    }

    func updater(_ updater: SPUUpdater, didFinishUpdateCycleFor updateCheck: SPUUpdateCheck, error: (any Error)?) {
        owner?.finished(error.flatMap(UpdateConfiguration.problem(from:)))
    }

    /// Installed, or skipped for good: the line about it goes. "Later" keeps it.
    /// During one-click install, keep `available` intact until relaunch so a workspace failure still leaves
    /// the client update button available.
    func updater(_ updater: SPUUpdater, userDidMake choice: SPUUserUpdateChoice, forUpdate updateItem: SUAppcastItem, state: SPUUserUpdateState) {
        if choice != .dismiss, owner?.isInstalling != true { owner?.foundNone() }
    }

    // A scheduled check never opens a window by itself: the app shows its own line instead (`UpdateNotice`).
    var supportsGentleScheduledUpdateReminders: Bool { true }
    func standardUserDriverShouldHandleShowingScheduledUpdate(_ update: SUAppcastItem, andInImmediateFocus immediateFocus: Bool) -> Bool { false }
    func standardUserDriverWillHandleShowingUpdate(_ handleShowingUpdate: Bool, forUpdate update: SUAppcastItem, state: SPUUserUpdateState) {
        if !handleShowingUpdate { owner?.found(update.displayVersionString) }
    }
}
