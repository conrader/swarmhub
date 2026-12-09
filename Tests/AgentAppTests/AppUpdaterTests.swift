import Combine
import Foundation
import Sparkle
import Testing
@testable import AgentApp

private let installedAppURL = URL(fileURLWithPath: "/Applications/SwarmHub.app")
private var updateInfo: [String: Any] {
    ["CFBundleIdentifier": SingleInstallation.bundleID, "SUFeedURL": "https://github.com/conrader/swarmhub/releases/download/updates/appcast.xml",
     "SUPublicEDKey": Data(repeating: 7, count: 32).base64EncodedString()]
}

@Test func updatesRequireAnInstalledBundleAndAValidSigningConfiguration() {
    func reason(_ info: [String: Any]) -> String? {
        UpdateConfiguration.unavailableReason(bundleURL: installedAppURL, info: info, environment: [:])
    }
    #expect(reason(updateInfo) == nil)
    #expect(UpdateConfiguration.unavailableReason(bundleURL: URL(fileURLWithPath: "/tmp/.build/debug"), info: updateInfo, environment: [:]) != nil)
    var info = updateInfo
    info.removeValue(forKey: "SUPublicEDKey")
    #expect(reason(info) != nil)
    for key in ["", "not-base64", Data(repeating: 1, count: 31).base64EncodedString(), Data(repeating: 1, count: 64).base64EncodedString()] {
        info["SUPublicEDKey"] = key
        #expect(reason(info) != nil)
    }
    info = updateInfo; info["SUFeedURL"] = "http://127.0.0.1:8123/appcast.xml"
    #expect(reason(info) != nil)
    let devURL = URL(fileURLWithPath: "/tmp/SwarmHub Dev.app")
    info["CFBundleIdentifier"] = "com.konrad.agentapp.update-rehearsal"
    #expect(UpdateConfiguration.unavailableReason(bundleURL: devURL, info: info, environment: [:]) == nil)
    #expect(UpdateConfiguration.unavailableReason(bundleURL: devURL, info: updateInfo, environment: [:]) != nil)
    for feed in ["http://example.com/appcast.xml", "http://127.0.0.1/appcast.xml", "http://localhost:8123/appcast.xml", "http://127.0.0.1.example.com:8123/appcast.xml", "https:///appcast.xml", "file:///tmp/appcast.xml", "https://user:password@example.com/feed", "https://example.com/feed#fragment"] {
        info = updateInfo; info["SUFeedURL"] = feed
        #expect(reason(info) != nil)
    }
}

@Test func updatesDoNotRunDuringAutomation() {
    for environment in [["SWARMHUB_DISABLE_UPDATES": "1"], ["AGENTAPP_SNAPSHOT": "/tmp/test.png"],
                        ["AGENTAPP_BENCHMARK": "1"],
                        ["XCTestConfigurationFilePath": "/tmp/tests.xctestconfiguration"]] {
        #expect(UpdateConfiguration.unavailableReason(bundleURL: installedAppURL, info: updateInfo, environment: environment) != nil)
    }
    #expect(UpdateConfiguration.unavailableReason(bundleURL: installedAppURL, info: updateInfo, environment: [:], arguments: ["AgentApp", "--ui-smoke", "/tmp/report.json"]) != nil)
    #expect(UpdateConfiguration.unavailableReason(bundleURL: installedAppURL, info: updateInfo, environment: ["AGENTAPP_APPEARANCE": "Dark"]) == nil)
}

@MainActor @Test func disabledUpdaterDoesNotOfferChecksOrChangePreferences() {
    let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
    #expect(updater.unavailableReason != nil && !updater.canCheckForUpdates)
    updater.checkForUpdates()
    updater.setAutomaticallyChecksForUpdates(true)
    updater.setAutomaticallyDownloadsUpdates(true)
    #expect(!updater.automaticallyChecksForUpdates && !updater.automaticallyDownloadsUpdates)
}

@MainActor @Test func aQueuedUpdateCheckExpiresAndCanBeRequestedAgain() async throws {
    let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
    let readiness = PassthroughSubject<Bool, Never>()
    var started = 0
    updater.queueManualCheck(readiness: readiness.eraseToAnyPublisher(), timeout: .milliseconds(30), isReady: { true }) { started += 1 }
    #expect(updater.manualCheckQueued && UpdateNotice.shared.manualCheckQueued)
    try await waitUntil(timeout: .seconds(3)) { !updater.manualCheckQueued }
    #expect(!UpdateNotice.shared.manualCheckQueued && updater.problem?.contains("stayed busy") == true)
    readiness.send(true)
    #expect(started == 0)

    updater.queueManualCheck(readiness: readiness.eraseToAnyPublisher(), isReady: { true }) { started += 1 }
    readiness.send(true)
    try await waitUntil(timeout: .seconds(3)) { started > 0 }
    #expect(started == 1 && !updater.manualCheckQueued && !UpdateNotice.shared.manualCheckQueued && updater.problem == nil)
}

@MainActor @Test func lastCheckStartsWithTheDateSparklePersisted() throws {
    let directory = temporaryStore().deletingLastPathComponent()
    defer { try? FileManager.default.removeItem(at: directory) }
    let bundleURL = directory.appending(path: "Fixture.app")
    let contents = bundleURL.appending(path: "Contents")
    try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
    let defaults = IsolatedDefaults()
    let info = ["CFBundleIdentifier": defaults.domainName, "CFBundlePackageType": "APPL", "CFBundleVersion": "1"]
    try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0).write(to: contents.appending(path: "Info.plist"))
    let host = try #require(Bundle(url: bundleURL))
    let checked = Date(timeIntervalSince1970: 1_760_000_000)
    defaults.set(checked, forKey: "SULastCheckTime")

    let driver = SPUStandardUserDriver(hostBundle: host, delegate: nil)
    let sparkle = SPUUpdater(hostBundle: host, applicationBundle: host, userDriver: driver, delegate: nil)
    let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
    updater.observeSparkleUpdater(sparkle)
    #expect(updater.lastCheck == checked)
}

@Test func canonicalInstallationAndOlderCopiesAreComparedByVersionThenBuild() {
    #expect(SingleInstallation.isInstalled(installedAppURL))
    #expect(SingleInstallation.isInstalled(URL(fileURLWithPath: "/Applications/../Applications/SwarmHub.app")))
    #expect(!SingleInstallation.isInstalled(URL(fileURLWithPath: "/Volumes/SwarmHub/SwarmHub.app")))
    #expect(!SingleInstallation.isInstalled(URL(fileURLWithPath: "/Applications/Old SwarmHub.app")))
    let old = AppBuildInfo(version: "0.6.8", build: "999")
    let current = AppBuildInfo(version: "0.8.5", build: "39")
    #expect(SingleInstallation.isNewer(current, than: old))
    #expect(!SingleInstallation.isNewer(old, than: current))
    #expect(!SingleInstallation.isNewer(current, than: current))
    #expect(SingleInstallation.isNewer(AppBuildInfo(version: "0.8.5", build: "40"), than: current))
}

@MainActor private final class SpyStandardUserDriver: NSObject, SPUUserDriver {
    var calls: [String] = []
    var pendingShowUpdateFoundReply: ((SPUUserUpdateChoice) -> Void)?
    var dismissInvokesShowUpdateFoundReplyWithDismiss = false
    func show(_ request: SPUUpdatePermissionRequest, reply: @escaping (SUUpdatePermissionResponse) -> Void) { calls.append("permission") }
    func showUserInitiatedUpdateCheck(cancellation: @escaping () -> Void) { calls.append("check") }
    func showUpdateFound(with appcastItem: SUAppcastItem, state: SPUUserUpdateState, reply: @escaping (SPUUserUpdateChoice) -> Void) {
        calls.append("found")
        pendingShowUpdateFoundReply = reply
    }
    func showUpdateReleaseNotes(with downloadData: SPUDownloadData) { calls.append("notes") }
    func showUpdateReleaseNotesFailedToDownloadWithError(_ error: any Error) { calls.append("notesFailed") }
    func showUpdateNotFoundWithError(_ error: any Error, acknowledgement: @escaping () -> Void) { calls.append("notFound"); acknowledgement() }
    func showUpdaterError(_ error: any Error, acknowledgement: @escaping () -> Void) { calls.append("error"); acknowledgement() }
    func showDownloadInitiated(cancellation: @escaping () -> Void) { calls.append("downloadInit") }
    func showDownloadDidReceiveExpectedContentLength(_ expectedContentLength: UInt64) { calls.append("expected") }
    func showDownloadDidReceiveData(ofLength length: UInt64) { calls.append("data") }
    func showDownloadDidStartExtractingUpdate() { calls.append("extractStart") }
    func showExtractionReceivedProgress(_ progress: Double) { calls.append("extractProgress") }
    func showReady(toInstallAndRelaunch reply: @escaping (SPUUserUpdateChoice) -> Void) { calls.append("ready") }
    func showInstallingUpdate(withApplicationTerminated applicationTerminated: Bool, retryTerminatingApplication: @escaping () -> Void) { calls.append("installing") }
    func showUpdateInstalledAndRelaunched(_ relaunched: Bool, acknowledgement: @escaping () -> Void) { calls.append("installed"); acknowledgement() }
    func dismissUpdateInstallation() {
        calls.append("dismiss")
        if dismissInvokesShowUpdateFoundReplyWithDismiss, let reply = pendingShowUpdateFoundReply {
            pendingShowUpdateFoundReply = nil
            reply(.dismiss)
        }
    }
    func showUpdateInFocus() { calls.append("focus") }
}

@MainActor @Test func oneClickUserDriverHoldsRelaunchUntilGateResolvesAndKeepsMenuInteractive() {
    let spy = SpyStandardUserDriver()
    let driver = AppUpdaterUserDriver(standard: spy)

    // Interactive menu check (no active one-click session) forwards straight to the standard driver.
    driver.showUserInitiatedUpdateCheck(cancellation: {})
    driver.showDownloadInitiated(cancellation: {})
    driver.showReady(toInstallAndRelaunch: { _ in })
    driver.showUpdateInFocus()
    #expect(spy.calls == ["check", "downloadInit", "ready", "focus"])
    spy.calls.removeAll()

    // One-click session: suppresses modal UI, reports download/extract progress, holds at ready until gate proceeds.
    let gate = AppUpdater.RelaunchGate()
    var phases: [AppUpdater.InstallPhase] = []
    var outcome: AppUpdater.OneClickOutcome?
    let session = AppUpdaterUserDriver.OneClickSession(
        gate: gate,
        initialVersion: "0.8.175",
        onPhase: { phases.append($0) },
        onFoundVersion: { _ in },
        onComplete: { result, _ in outcome = result }
    )
    #expect(!driver.beginOneClick(session))

    driver.showUserInitiatedUpdateCheck(cancellation: {})
    driver.showDownloadInitiated(cancellation: {})
    driver.showDownloadDidReceiveExpectedContentLength(200)
    driver.showDownloadDidReceiveData(ofLength: 100)
    driver.showDownloadDidStartExtractingUpdate()
    driver.showExtractionReceivedProgress(0.5)

    var relaunchChoice: SPUUserUpdateChoice?
    driver.showReady(toInstallAndRelaunch: { choice in relaunchChoice = choice })

    #expect(spy.calls.isEmpty, "one-click install must not open Sparkle standard modals")
    #expect(relaunchChoice == nil, "must hold relaunch while workspace gate is pending")
    #expect(phases.last == .waitingForWorkspace)

    gate.resolve(.proceed)
    #expect(relaunchChoice == .install, "opening gate must auto-reply .install with zero extra clicks")
    #expect(phases.last == .installing)

    var acknowledged = false
    driver.showUpdateInstalledAndRelaunched(true) { acknowledged = true }
    #expect(acknowledged && outcome == .launchedRelaunch)
}

@MainActor @Test func oneClickUserDriverAbortsRelaunchOrDownloadWhenGateRejects() {
    // Abort while waiting at showReadyToInstallAndRelaunch -> replies .dismiss cleanly.
    do {
        let spy = SpyStandardUserDriver()
        let driver = AppUpdaterUserDriver(standard: spy)
        let gate = AppUpdater.RelaunchGate()
        var outcome: AppUpdater.OneClickOutcome?
        let session = AppUpdaterUserDriver.OneClickSession(
            gate: gate, initialVersion: "0.8.175",
            onPhase: { _ in }, onFoundVersion: { _ in },
            onComplete: { result, _ in outcome = result }
        )
        driver.beginOneClick(session)

        var relaunchChoice: SPUUserUpdateChoice?
        driver.showReady(toInstallAndRelaunch: { relaunchChoice = $0 })
        #expect(relaunchChoice == nil)

        gate.resolve(.abort)
        #expect(relaunchChoice == .dismiss, "aborting gate must dismiss instead of relaunching")
        #expect(outcome == .abortedByWorkspace)
    }

    // Abort mid-download -> invokes download cancellation immediately and finishes cleanly on dismiss.
    do {
        let spy = SpyStandardUserDriver()
        let driver = AppUpdaterUserDriver(standard: spy)
        let gate = AppUpdater.RelaunchGate()
        var outcome: AppUpdater.OneClickOutcome?
        let session = AppUpdaterUserDriver.OneClickSession(
            gate: gate, initialVersion: "0.8.175",
            onPhase: { _ in }, onFoundVersion: { _ in },
            onComplete: { result, _ in outcome = result }
        )
        driver.beginOneClick(session)

        var cancelled = false
        driver.showDownloadInitiated { cancelled = true }
        gate.resolve(.abort)
        #expect(cancelled, "aborting gate during download must cancel the Sparkle download")

        driver.dismissUpdateInstallation()
        #expect(outcome == .abortedByWorkspace)
    }
}

@MainActor @Test func oneClickTakeoverIgnoresDismissFromStandardDriverAndStillRepliesInstall() {
    // Regression: when beginOneClick takes over a pending scheduled offer and dismisses the
    // standard driver, standard.dismissUpdateInstallation() may invoke its showUpdateFound reply
    // closure with .dismiss. The guarded wrapper must ignore that stale dismiss so the real reply
    // still receives .install.
    do {
        let spy = SpyStandardUserDriver()
        spy.dismissInvokesShowUpdateFoundReplyWithDismiss = true
        let driver = AppUpdaterUserDriver(standard: spy)

        var realChoices: [SPUUserUpdateChoice] = []
        driver.handleUpdateFound(
            version: "0.8.175",
            stage: .notDownloaded,
            userInitiated: false,
            isInformationOnly: false,
            reply: { realChoices.append($0) },
            forwardToStandard: { forwarded in
                spy.calls.append("found")
                spy.pendingShowUpdateFoundReply = forwarded
            }
        )
        #expect(driver.hasPendingScheduledOffer)
        #expect(spy.calls == ["found"] && realChoices.isEmpty)

        var foundVersion: String?
        let session = AppUpdaterUserDriver.OneClickSession(
            gate: AppUpdater.RelaunchGate(initialDecision: .proceed),
            initialVersion: nil,
            onPhase: { _ in },
            onFoundVersion: { foundVersion = $0 },
            onComplete: { _, _ in }
        )
        let tookOver = driver.beginOneClick(session)
        #expect(tookOver)
        #expect(!driver.hasPendingScheduledOffer)
        #expect(spy.calls == ["found", "dismiss"])
        #expect(foundVersion == "0.8.175")
        #expect(realChoices == [.install], "dismiss from standard driver must not consume once(.dismiss) and cancel takeover")
    }

    // Without takeover, the standard driver's reply closure still forwards the user's choice normally.
    do {
        let spy = SpyStandardUserDriver()
        let driver = AppUpdaterUserDriver(standard: spy)
        var realChoices: [SPUUserUpdateChoice] = []
        driver.handleUpdateFound(
            version: "0.8.175",
            stage: .notDownloaded,
            userInitiated: false,
            isInformationOnly: false,
            reply: { realChoices.append($0) },
            forwardToStandard: { forwarded in
                spy.pendingShowUpdateFoundReply = forwarded
            }
        )
        #expect(driver.hasPendingScheduledOffer)
        spy.pendingShowUpdateFoundReply?(.skip)
        #expect(!driver.hasPendingScheduledOffer)
        #expect(realChoices == [.skip])
    }
}

@MainActor @Test func oneClickInstallFailureKeepsUpdateRetryableAndClearsOnRetry() async {
    let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
    updater.setTestState(available: "0.8.175", isChecking: false, lastCheck: .now, unavailableReason: nil)

    updater.oneClickInstallOverride = { _ in .failed("The update archive could not be verified.") }
    let failed = await updater.installUpdateNow()
    #expect(failed == .failed("The update archive could not be verified."))
    #expect(updater.available == "0.8.175")
    #expect(updater.problem == nil, "install failure must not set check problem")
    #expect(updater.installProblem == "The update archive could not be verified.")

    let failedLine = SoftwareUpdatePane.AppLine(
        version: "0.8.174",
        available: updater.available,
        lastCheck: updater.lastCheck,
        problem: updater.problem,
        installProblem: updater.installProblem
    )
    #expect(failedLine.state == .available("0.8.175"), "update must remain retryable after install failure")
    #expect(failedLine.sentence.contains("Could not install update: The update archive could not be verified."))
    #expect(!failedLine.sentence.contains("Could not check:"))

    // Starting a retry clears installProblem immediately and leaves it cleared on success.
    var problemClearedDuringRetry = false
    updater.oneClickInstallOverride = { _ in
        problemClearedDuringRetry = (updater.installProblem == nil)
        return .launchedRelaunch
    }
    let retried = await updater.installUpdateNow()
    #expect(retried == .launchedRelaunch)
    #expect(problemClearedDuringRetry && updater.installProblem == nil)
}
