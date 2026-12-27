import Foundation
import Testing
import UserNotifications
@testable import AgentApp

// A new person's first minutes on a Mac: when macOS is asked about notifications, moving the app to Applications,
// advice that fits what went wrong, one start limit, stopping a download, and the same pairing words on both devices.

private let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

@MainActor @Suite struct NotificationPermissionTests {
    private actor Asked {
        private(set) var checks = 0, requests = 0
        func check() { checks += 1 }
        func request() { requests += 1 }
    }

    private func makeStore(_ status: UNAuthorizationStatus, asked: Asked) -> (AppStore, Bot, UserDefaults) {
        let defaults = isolatedDefaults()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        let bot = Bot(name: "Ada", backend: .herdr)
        store.bots = [bot]
        store.notificationBook.deliver = { _ in }
        store.notificationBook.permission = NotificationPermission(status: { await asked.check(); return status },
                                                                   request: { await asked.request(); return true })
        return (store, bot, defaults)
    }

    @Test func macOSIsAskedOnceAndOnlyAfterTheFirstReply() async throws {
        let asked = Asked()
        let (store, bot, defaults) = makeStore(.notDetermined, asked: asked)
        #expect(!defaults.bool(forKey: NotificationPermission.askedKey))
        let question = try #require(store.askToNotifyAfterReply(from: bot))
        // A second reply while the question is on screen does not ask again.
        #expect(store.askToNotifyAfterReply(from: bot) == nil)
        await question.value
        let requests = await asked.requests
        #expect(requests == 1)
        #expect(defaults.bool(forKey: NotificationPermission.askedKey))
        #expect(store.askToNotifyAfterReply(from: bot) == nil)
    }

    @Test(arguments: [UNAuthorizationStatus.denied, .authorized, .provisional]) func anAnswerAlreadyGivenStands(_ status: UNAuthorizationStatus) async throws {
        let asked = Asked()
        let (store, bot, _) = makeStore(status, asked: asked)
        await store.askToNotifyAfterReply(from: bot)?.value
        let requests = await asked.requests, checks = await asked.checks
        #expect(requests == 0 && checks == 1)
        #expect(store.askToNotifyAfterReply(from: bot) == nil, "macOS is not even looked at again")
    }

    @Test func nothingIsAskedWhenNotificationsAreOffOrForSampleBots() {
        let asked = Asked()
        let (store, bot, defaults) = makeStore(.notDetermined, asked: asked)
        NotificationLevel.save(.off, to: defaults)
        #expect(store.askToNotifyAfterReply(from: bot) == nil && !defaults.bool(forKey: NotificationPermission.askedKey))
        NotificationLevel.save(.criticalOnly, to: defaults)
        #expect(store.askToNotifyAfterReply(from: Bot(name: "Sample", backend: .mock)) == nil)
    }

    @Test func aReplyThatArrivesAsks() async throws {
        let asked = Asked()
        let (store, bot, _) = makeStore(.notDetermined, asked: asked)
        store.directReplyArrived(ChatMessage(role: .assistant, content: "Hello!"), from: bot)
        var requests = 0
        for _ in 0..<200 {
            requests = await asked.requests
            if requests > 0 { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(requests == 1)
    }
}

@Suite struct MoveToApplicationsTests {
    private let downloads = URL(fileURLWithPath: "/Users/ada/Downloads", isDirectory: true)

    @Test func onlyATemporaryPlaceIsOfferedTheMove() {
        func place(_ path: String, readOnly: Bool = false) -> MoveToApplications.Place? {
            MoveToApplications.place(of: URL(fileURLWithPath: path, isDirectory: true), downloads: downloads, volumeIsReadOnly: readOnly)
        }
        #expect(place("/Volumes/SwarmHub/SwarmHub.app", readOnly: true) == .diskImage)
        #expect(place("/Volumes/Work/SwarmHub.app") == nil, "a disk the person installs apps on")
        #expect(place("/Users/ada/Downloads/SwarmHub.app") == .downloads && place("/Users/ada/Downloads/new/SwarmHub.app") == .downloads)
        #expect(place("/private/var/folders/x/T/AppTranslocation/1-2/d/SwarmHub.app", readOnly: true) == .translocated)
        #expect(place("/Applications/SwarmHub.app") == nil && place("/Users/ada/Applications/SwarmHub.app") == nil && place("/Users/ada/Downloads2/SwarmHub.app") == nil)
    }

    @Test func nothingIsReplacedSilentlyOrWhileItIsOpen() {
        let running = AppBuildInfo(version: "0.8.24", build: "240")
        func plan(_ version: String, ours: Bool = true, intact: Bool = true, open: Bool = false) -> MoveToApplications.Plan {
            MoveToApplications.plan(running: running, installed: .init(isOurs: ours, info: AppBuildInfo(version: version, build: "240"), isIntact: intact, isRunning: open))
        }
        #expect(MoveToApplications.plan(running: running, installed: nil) == .copy)
        #expect(plan("0.8.23") == .replace(version: "0.8.23"))
        #expect(plan("0.8.23", open: true) == .refuse(.installedIsOpen))
        #expect(plan("0.8.24") == .openInstalled && plan("0.9.0", open: true) == .openInstalled)
        #expect(plan("0.8.24", intact: false) == .replace(version: "0.8.24"))
        #expect(plan("0.1.0", ours: false) == .refuse(.otherApp))
    }

    @Test func theCopyIsCheckedAndAnOldOneIsSetAside() throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appending(path: "move-\(UUID().uuidString)", directoryHint: .isDirectory)
        defer { try? files.removeItem(at: root) }
        let applications = root.appending(path: "Applications"), source = root.appending(path: "Image/SwarmHub.app")
        let target = applications.appending(path: "SwarmHub.app"), aside = root.appending(path: "old.app")
        for folder in [applications, source] { try files.createDirectory(at: folder, withIntermediateDirectories: true) }
        try Data("new".utf8).write(to: source.appending(path: "program"))
        func installed() throws -> String { try String(contentsOf: target.appending(path: "program"), encoding: .utf8) }
        func names() throws -> [String] { try files.contentsOfDirectory(atPath: applications.path) }
        let setAside: (URL) throws -> URL? = { try files.moveItem(at: $0, to: aside); return aside }

        // A copy that fails its check leaves nothing behind.
        #expect(throws: MoveToApplications.Problem.notCopied) { try MoveToApplications.install(source, at: target, replacing: false, verify: { _ in false }, setAside: setAside) }
        #expect(try names().isEmpty)
        try MoveToApplications.install(source, at: target, replacing: false, verify: { _ in true }, setAside: setAside)
        #expect(try installed() == "new" && names() == ["SwarmHub.app"] && files.fileExists(atPath: source.path))

        try Data("old".utf8).write(to: target.appending(path: "program"))
        #expect(throws: MoveToApplications.Problem.otherApp) { try MoveToApplications.install(source, at: target, replacing: false, verify: { _ in true }, setAside: setAside) }
        #expect(try installed() == "old", "without a yes, what is there stays")
        #expect(throws: MoveToApplications.Problem.notCopied) {
            try MoveToApplications.install(source, at: target, replacing: true, verify: { _ in true }, setAside: { _ in throw CocoaError(.fileWriteNoPermission) })
        }
        #expect(try installed() == "old")
        try MoveToApplications.install(source, at: target, replacing: true, verify: { _ in true }, setAside: setAside)
        #expect(try installed() == "new" && names() == ["SwarmHub.app"])
        #expect(try String(contentsOf: aside.appending(path: "program"), encoding: .utf8) == "old")
    }

    @MainActor @Test func notNowIsRemembered() {
        let defaults = isolatedDefaults()
        let model = MoveToApplicationsModel(available: true, defaults: defaults)
        #expect(model.showsBanner)
        model.decline()
        #expect(!model.showsBanner && model.available && !MoveToApplicationsModel(available: true, defaults: defaults).showsBanner)
        #expect(!MoveToApplicationsModel.shared.available, "never offered in a test run")
    }
}

@Suite struct SetupAdviceTests {
    @Test func adviceFollowsWhatWentWrong() {
        func advice(_ kind: String) -> HerdrLocalAdvice? { HerdrLocalAdvice(for: HerdrLocalFailure(kind: kind, message: "No.")) }
        #expect(advice("core_download") == .checkInternet && advice("core_unavailable") == .useServer && advice("core_signature") == .downloadAgain)
        #expect(advice("core_install") == .freeSpace && advice("not_placed") == .freeSpace && advice("not_started") == .waitForStart && advice("not_run") == .restartMac)
        // These sentences say what to do themselves.
        for kind in ["port_busy", "no_session", "setup_busy", "failed", HerdrOneServer.notTheServerKind] { #expect(advice(kind) == nil, "\(kind)") }
        #expect(HerdrLocalAdvice(for: WorkspaceRelease.Failure.unreachable) == .checkInternet && HerdrLocalAdvice(for: URLError(.notConnectedToInternet)) == .checkInternet)
        #expect(HerdrLocalAdvice(for: WorkspaceRelease.Failure.noProgram("x86_64-macos")) == .useServer)
        for failure in [WorkspaceRelease.Failure.unsigned, .unreadable, .elsewhere, .mismatch] { #expect(HerdrLocalAdvice(for: failure) == .downloadAgain) }
        #expect(Set(HerdrLocalAdvice.allCases.map(\.line)).count == HerdrLocalAdvice.allCases.count)
    }

    @Test func aFailureWhileDownloadingIsNotAlwaysTheInternet() {
        let disk = HerdrLocalFailure(kind: "not_placed", message: "Could not be saved.")
        #expect(HerdrLocalSetup.failure(disk, during: .verifying) == .failedDownload("Could not be saved.", .freeSpace))
        #expect(HerdrLocalSetup.failure(HerdrLocalFailure(kind: "setup_busy", message: "Busy."), during: .checkingRelease) == .failed("Busy."))
        // Herdr Core's download belongs to the installation: trying again looks at the service first.
        #expect(HerdrLocalSetup.failure(HerdrLocalFailure(kind: "core_download", message: "Offline."), during: .fetchingCore) == .failed("Offline.", .checkInternet))
        #expect(HerdrLocalSetup.failure(HerdrLocalFailure(kind: "port_busy", message: "Busy."), during: .installing) == .failed("Busy."))
    }
}

@Suite struct SetupStartAndStopTests {
    @Test func everyWaitForAStartIsTheSame() throws {
        let limit = HerdrLocalService.startLimitSeconds
        #expect(limit == 75)
        let service = try String(contentsOf: repoRoot.appending(path: "HerdrWorkspace/src/service.rs"), encoding: .utf8)
        func seconds(_ name: String) -> Int? {
            service.components(separatedBy: "const \(name): u64 = ").dropFirst().first.flatMap { Int($0.prefix { $0.isNumber }) }
        }
        let command = try #require(seconds("CORE_COMMAND_SECS")), listen = try #require(seconds("CORE_LISTEN_SECS"))
        #expect(command + listen == limit)
        #expect(service.contains("Instant::now() + START_LIMIT"))
        #expect(HerdrRemoteSetup.linuxMoveSetup(port: 8787).contains("$(date +%s) + \(limit) ))"))
        #expect(HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "box.ts.net:8444", port: 8787)?.contains("$(date +%s) + \(limit) ))") == true)
    }

    @Test func aDownloadCanBeStoppedAndTheInstallationCannot() {
        let steps: [HerdrLocalSetup.Step] = [.checkingRelease, .fetching(.init(received: 1, total: 2, attempt: 1)), .verifying, .fetchingCore]
        for step in steps { #expect(HerdrLocalSetup.working(step).canStopDownload && !HerdrLocalSetup.working(step).isInstalling) }
        #expect(!HerdrLocalSetup.working(.installing).canStopDownload && !HerdrLocalSetup.working(.checkingConnection).canStopDownload)
        #expect(!HerdrLocalSetup.stopped.isWorking && !HerdrLocalSetup.stopped.canStopDownload)
        for status in [WizardCopy.checkingRemote, WizardCopy.checkingRemoteRelease, WizardCopy.verifyingRemoteDownload, WizardCopy.remoteDownload(.init(received: 1, total: 2, attempt: 2))] {
            #expect(WizardCopy.remoteCanStop(at: status), "\(status)")
        }
        for status in [WizardCopy.sendingRemote, WizardCopy.updatingRemote, WizardCopy.startingRemote, WizardCopy.checkingRemoteAIs] {
            #expect(!WizardCopy.remoteCanStop(at: status), "\(status)")
        }
        #expect(!WizardCopy.remoteCanStop(at: nil))
    }

    /// Stand-ins for the service program, which writes `started` and then takes a while.
    private func standIn(_ body: String, hasCore: Bool) throws -> (HerdrLocalService, URL) {
        let home = FileManager.default.temporaryDirectory.appending(path: "stop-\(UUID().uuidString)")
        let service = HerdrLocalService(home: home.path)
        try service.place(Data("#!/bin/sh\ntouch \"$HOME/started\"\n\(body)\n".utf8))
        if hasCore {
            #expect(FileManager.default.createFile(atPath: home.appending(path: ".local/bin/herdr-core").path, contents: Data("#!/bin/sh\n".utf8), attributes: [.posixPermissions: 0o755]))
        }
        return (service, home)
    }

    private func waitForStart(in home: URL) async throws {
        for _ in 0..<500 where !FileManager.default.fileExists(atPath: home.appending(path: "started").path) { try await Task.sleep(for: .milliseconds(10)) }
    }

    @Test func stoppingEndsTheProgramWhileHerdrCoreIsOnItsWay() async throws {
        let (service, home) = try standIn("exec /bin/sleep 30", hasCore: false)
        defer { try? FileManager.default.removeItem(at: home) }
        let install = Task { try await service.install(port: 8787) }
        try await waitForStart(in: home)
        let stopped = ContinuousClock.now
        install.cancel()
        await #expect(throws: CancellationError.self) { _ = try await install.value }
        #expect(ContinuousClock.now - stopped < .seconds(10))
    }

    @Test func anInstallationUnderWayIsLetFinish() async throws {
        let (service, home) = try standIn("/bin/sleep 1; touch \"$HOME/finished\"; echo '{\"ok\":false,\"error\":\"done\",\"kind\":\"failed\"}'", hasCore: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let install = Task { try await service.install(port: 8787) }
        try await waitForStart(in: home)
        install.cancel()
        await #expect(throws: HerdrLocalFailure(kind: "failed", message: "done")) { _ = try await install.value }
        #expect(FileManager.default.fileExists(atPath: home.appending(path: "finished").path))
    }
}

@Suite struct PairingWordsTests {
    private func strings(_ path: String) throws -> [String: String] {
        let data = try Data(contentsOf: repoRoot.appending(path: path))
        return try #require(try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: String])
    }

    /// The iPhone tells the person what to press on the Mac: in every language it names what the Mac shows.
    @Test(arguments: L10n.supportedLocales) func theIPhoneNamesTheMacsButtons(_ locale: String) throws {
        let mac = try strings("Resources/Localization/\(locale).lproj/Localizable.strings")
        let phone = try strings("Apps/iOS/SwarmHub/\(locale).lproj/Localizable.strings")
        let way = try #require(phone["In SwarmHub for Mac: Settings → Servers → Connect your iPhone → Show QR code."])
        for key in ["Settings", "Servers", "Connect your iPhone", "Show QR code"] {
            let word = try #require(mac[key], "\(key) in \(locale)")
            #expect(way.contains(word), "\(locale): \(way) does not say \(word)")
        }
        #expect(phone["Access key"] == mac["Access key"])
        #expect(phone["Access token"] == nil && phone["Scan the code from your Mac"] == nil && phone["Scan the QR code from your Mac"] != nil)
    }
}
