import Foundation

/// What `swarmhub-herdr service status|install --json` says about this Mac (`HerdrWorkspace/src/service.rs`): the
/// service program, Herdr Core, the job that keeps the service running, and the agent programs it looked for. Every
/// name and sentence here is the service's own; the app adds none.
struct HerdrLocalReport: Decodable, Equatable, Sendable {
    struct Job: Decodable, Equatable, Sendable { let installed: Bool; let loaded: Bool; let answers: Bool; var pid: Int? = nil; let label: String }
    struct Core: Decodable, Equatable, Sendable { let installed: Bool; var path: String? = nil; var version: String? = nil; let running: Bool }
    /// An agent program the service has a starter template for. `how`: what to do when it is not on this Mac.
    /// `firstTime`: what it asks a person the first time it starts for the service, and what the answer allows.
    struct Program: Decodable, Equatable, Identifiable, Sendable {
        let id: String; let name: String; let installed: Bool; let template: String; let how: String
        var templateWritten: Bool? = nil
        var firstTime: String? = nil
    }
    let version: String; let target: String; let canInstall: Bool; let program: String; let port: Int
    let service: Job; let core: Core; let programs: [Program]
    var canAddAi: Bool? = nil
    var agentsFolder: String? = nil, dataFolder: String? = nil
    /// After an install: what it did, one sentence each.
    var did: [String]? = nil
    /// After an install that answered the AIs' first-time questions: per AI program, whether nothing will be asked
    /// (`done`), what was done (`what`) or why not (`why`).
    struct FirstTime: Decodable, Equatable, Sendable { let id: String; let done: Bool; var what: String? = nil; var why: String? = nil }
    var firstTime: [FirstTime]? = nil

    /// The agent programs that are not on this Mac, each with what to do about it.
    var missing: [Program] { programs.filter { !$0.installed } }
    func program(template: String) -> Program? { programs.first { $0.template == template } }
}

/// What `service remove --json` says: what it took away and what it left, one sentence each.
struct HerdrLocalRemoval: Decodable, Equatable, Sendable { var did: [String] = []; var kept: [String] = [] }

/// Why a service command ended without doing what was asked, with the service's own word for it (`kind`):
/// `port_busy`, `no_session`, `core_download`, `core_unavailable`, `core_signature`, `core_install`, `not_started`,
/// `failed`; and the app's own `not_run` when the program could not be run at all. `HerdrLocalAdvice` says what to do.
struct HerdrLocalFailure: LocalizedError, Equatable, Sendable {
    let kind: String; let message: String
    var errorDescription: String? { message }
}

/// The SwarmHub service program on this Mac: where it is put, and its `service` commands run as child processes.
/// The app puts the program there only after it has checked it against the signed release (`WorkspaceRelease`);
/// everything else about setting this Mac up is the program's own work. Foundation only.
struct HerdrLocalService: Sendable {
    /// The home folder everything goes under. The app's own, so a check with a scratch home touches nothing else.
    var home = NSHomeDirectory()
    /// Added to the child's environment on top of the app's own; checks name scratch folders and a job name here.
    var environment: [String: String] = [:]
    var label: String? = nil

    /// How long a workspace service may take to answer after it was started. It opens its port only once Herdr Core
    /// listens, and Core may take this long (`START_LIMIT` in `service.rs`). Every place that waits for a start uses it.
    static let startLimitSeconds = 75

    /// The kind of machine this app runs on, as releases name it.
    static var target: String {
        #if arch(arm64)
        "aarch64-macos"
        #else
        "x86_64-macos"
        #endif
    }

    private func path(_ relative: String) -> String { (home as NSString).appendingPathComponent(relative) }
    var programPath: String { path(".local/bin/swarmhub-herdr") }
    var isPlaced: Bool { FileManager.default.isExecutableFile(atPath: programPath) }
    /// Herdr Core's command where Herdr's own installer puts it. Other programs can be called `hc` too, so that name
    /// counts only when it leads to Herdr Core's program. The service checks the signature (`service.rs`).
    private var coreCommand: String? {
        let own = path(".local/bin/herdr-core"), short = path(".local/bin/hc"), files = FileManager.default
        if files.isExecutableFile(atPath: own) { return own }
        let leadsToCore = URL(fileURLWithPath: short).resolvingSymlinksInPath().lastPathComponent == "herdr-core"
        return leadsToCore && files.isExecutableFile(atPath: short) ? short : nil
    }
    /// Herdr Core is already here, so setting up need not fetch it.
    var hasCore: Bool { coreCommand != nil }
    /// Herdr Core's command, for opening one of its terminals.
    var corePath: String { coreCommand ?? path(".local/bin/herdr-core") }

    private struct ReleaseProof: Codable {
        let manifest: Data
        let signature: String
    }

    private var proofURL: URL { URL(fileURLWithPath: programPath).appendingPathExtension("release.json") }

    /// Reuse a service whose installed bytes still match a manifest signed by the bundled release key.
    func hasVerifiedProgram(publicKey: String = WorkspaceRelease.bundledKey) -> Bool {
        guard isPlaced, let data = try? Data(contentsOf: proofURL),
              let proof = try? JSONDecoder().decode(ReleaseProof.self, from: data),
              let release = try? WorkspaceRelease.verified(manifest: proof.manifest, signature: proof.signature, publicKey: publicKey) else { return false }
        return matchesInstalledProgram(release)
    }

    func matchesInstalledProgram(_ release: WorkspaceRelease) -> Bool {
        guard isPlaced, let asset = release.asset(for: Self.target) else { return false }
        let url = URL(fileURLWithPath: programPath)
        guard (try? url.resourceValues(forKeys: [.fileSizeKey]))?.fileSize == asset.size,
              let program = try? Data(contentsOf: url, options: .mappedIfSafe) else { return false }
        return WorkspaceRelease.matches(program, asset)
    }

    func rememberVerifiedProgram(_ release: WorkspaceRelease) {
        let proof = ReleaseProof(manifest: release.manifestData, signature: release.signature)
        if let data = try? JSONEncoder().encode(proof) { try? data.write(to: proofURL, options: .atomic) }
    }

    /// Puts a checked program in place in one step, for this account to run.
    func place(_ program: Data) throws {
        try Task.checkCancellation()
        let target = URL(fileURLWithPath: programPath), folder = target.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let draft = folder.appendingPathComponent(".swarmhub-herdr-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: draft) }
        guard FileManager.default.createFile(atPath: draft.path, contents: program, attributes: [.posixPermissions: 0o755]) else {
            throw HerdrLocalFailure(kind: "not_placed", message: "The \(AppConstants.name) service could not be saved in \(folder.path).")
        }
        try Task.checkCancellation()
        guard rename(draft.path, target.path) == 0 else {
            throw HerdrLocalFailure(kind: "not_placed", message: "The \(AppConstants.name) service could not be saved in \(folder.path).")
        }
    }

    func status(port: Int? = nil) async throws -> HerdrLocalReport { try Self.answer(try await run("status", port: port, limit: 60)) }
    /// Sets this Mac up: Herdr Core when it is missing, the access key, the starter templates, and the job that starts
    /// the service now and at every login. Returns once the service answers.
    /// `answerFirstTime`: the person agreed that the questions an AI asks the first time are answered for them, for
    /// the bots' folder and the service's own reporting commands only.
    /// Cancelling the task ends the program only while Herdr Core is still on its way: until Core's command is here,
    /// `install` has changed nothing of the service. After that it is let finish.
    func install(port: Int, answerFirstTime: Bool = false) async throws -> HerdrLocalReport {
        try Self.answer(try await run("install", port: port, limit: 900, extra: answerFirstTime ? ["--answer-first-time"] : [],
                                      stoppable: { !hasCore }))
    }
    /// Looks until the service and Herdr Core answer; nil when they do not before `deadline`.
    func waitUntilReady(port: Int, until deadline: ContinuousClock.Instant, pause: Duration = .seconds(1)) async throws -> HerdrLocalReport? {
        while ContinuousClock.now < deadline {
            if let report = try? await status(port: port), report.service.answers, report.core.running { return report }
            try await Task.sleep(for: pause)
        }
        return nil
    }
    /// Stops the service and removes what `install` put on this Mac. Conversations stay.
    func remove() async throws -> HerdrLocalRemoval {
        let report: HerdrLocalRemoval = try Self.answer(try await run("remove", port: nil, limit: 120))
        if !isPlaced { try? FileManager.default.removeItem(at: proofURL) }
        return report
    }

    private struct Refusal: Decodable { let error: String; var kind: String? = nil }

    /// A command's answer, or its refusal in the service's own sentence.
    static func answer<T: Decodable>(_ output: Data) throws -> T {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        if let refusal = try? decoder.decode(Refusal.self, from: output) { throw HerdrLocalFailure(kind: refusal.kind ?? "failed", message: refusal.error) }
        guard let answer = try? decoder.decode(T.self, from: output) else {
            throw HerdrLocalFailure(kind: "failed", message: "The \(AppConstants.name) service on this Mac gave an answer the app could not read.")
        }
        return answer
    }

    func arguments(_ verb: String, port: Int?, extra: [String] = []) -> [String] {
        let options = (port.map { ["--port", String($0)] } ?? []) + (label.map { ["--label", $0] } ?? [])
        return ["service", verb] + options + extra + ["--json"]
    }

    /// A child process that a cancelled task may end, also when the cancel comes before the process has started.
    private final class Child: @unchecked Sendable {
        let process = Process()
        private let lock = NSLock()
        private var ended = false
        var wasEnded: Bool { lock.withLock { ended } }
        func start() throws {
            try lock.withLock {
                if ended { throw CancellationError() }
                try process.run()
            }
        }
        func end() {
            lock.withLock {
                ended = true
                if process.isRunning { process.terminate() }
            }
        }
    }

    /// Runs one `service` command and returns what it printed. It is ended when it takes longer than `limit` seconds,
    /// and when the task is cancelled while `stoppable` says so.
    private func run(_ verb: String, port: Int?, limit: TimeInterval, extra: [String] = [],
                     stoppable: @escaping @Sendable () -> Bool = { false }) async throws -> Data {
        let child = Child(), process = child.process, out = Pipe()
        process.executableURL = URL(fileURLWithPath: programPath); process.arguments = arguments(verb, port: port, extra: extra)
        process.environment = ProcessInfo.processInfo.environment.merging(["HOME": home]) { _, new in new }.merging(environment) { _, new in new }
        process.standardInput = FileHandle.nullDevice; process.standardOutput = out; process.standardError = FileHandle.nullDevice
        let notRun = HerdrLocalFailure(kind: "not_run", message: "The \(AppConstants.name) service on this Mac could not be run.")
        return try await withTaskCancellationHandler { try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                do { try child.start() } catch { continuation.resume(throwing: error is CancellationError ? error : notRun as any Error); return }
                let timer = DispatchWorkItem { if process.isRunning { process.terminate() } }
                DispatchQueue.global().asyncAfter(deadline: .now() + limit, execute: timer)
                let data = out.fileHandleForReading.readDataToEndOfFile()
                process.waitUntilExit(); timer.cancel()
                if child.wasEnded { continuation.resume(throwing: CancellationError()) }
                else if data.isEmpty { continuation.resume(throwing: notRun) } else { continuation.resume(returning: data) }
            }
        } } onCancel: { if stoppable() { child.end() } }
    }
}

/// Getting this Mac ready from the setup window, when nothing answers here yet: offered with what will be installed,
/// under way, or stopped with the reason in one sentence.
enum HerdrLocalSetup: Equatable, Sendable {
    enum Step: Equatable, Sendable {
        case checkingRelease
        case fetching(WorkspaceRelease.DownloadProgress)
        case verifying
        /// The service program is fetching Herdr Core. Nothing of the service has changed yet, so this can be stopped.
        case fetchingCore
        case installing
        case checkingConnection
    }
    /// `hasCore`: Herdr Core is already on this Mac, so it is not installed again.
    case offer(hasCore: Bool)
    case working(Step)
    /// The person stopped the download.
    case stopped
    case failedDownload(String, HerdrLocalAdvice? = nil)
    case failed(String, HerdrLocalAdvice? = nil)

    var isWorking: Bool { if case .working = self { true } else { false } }

    var isInstalling: Bool { self == .working(.installing) }
    var canStopDownload: Bool {
        switch self {
        case .working(.checkingRelease), .working(.fetching), .working(.verifying), .working(.fetchingCore): true
        default: false
        }
    }

    var downloadFailed: Bool { if case .failedDownload = self { true } else { false } }

    /// How setup stopped, with the advice that fits what went wrong. `step`: what it was doing.
    static func failure(_ error: Error, during step: Step?) -> HerdrLocalSetup {
        let downloading = switch step {
        case .checkingRelease, .fetching, .verifying: (error as? HerdrLocalFailure)?.kind != "setup_busy"
        default: false
        }
        let line = Self.line(for: error), advice = HerdrLocalAdvice(for: error)
        return downloading ? .failedDownload(line, advice) : .failed(line, advice)
    }

    /// One sentence for a failure, whatever threw it: the service's own, the release check's, or the network's.
    static func line(for error: Error) -> String {
        if let failure = error as? HerdrLocalFailure { return failure.message }
        if let failure = error as? WorkspaceRelease.Failure {
            switch failure {
            case .unreachable: return L10n.tr("This Mac could not finish downloading the %@ service.", AppConstants.name)
            case .noProgram: return "This version of the \(AppConstants.name) service is not published for this kind of Mac yet."
            default: return failure.localizedDescription
            }
        }
        return error.localizedDescription
    }
}


/// What to do about a setup that stopped, chosen by what went wrong and never by where. nil: the failure's own
/// sentence already says what to do (a busy port, a Mac nobody is logged in at).
enum HerdrLocalAdvice: Equatable, Sendable, CaseIterable {
    case checkInternet, useServer, downloadAgain, freeSpace, waitForStart, restartMac

    init?(for error: Error) {
        switch error {
        case let failure as HerdrLocalFailure:
            switch failure.kind {
            case "core_download": self = .checkInternet
            case "core_unavailable": self = .useServer
            case "core_signature": self = .downloadAgain
            case "core_install", "not_placed": self = .freeSpace
            case "not_started", "core_start": self = .waitForStart
            case "not_run": self = .restartMac
            default: return nil
            }
        case let failure as WorkspaceRelease.Failure:
            switch failure {
            case .unreachable: self = .checkInternet
            case .timedOut: return nil
            case .noProgram: self = .useServer
            case .unsigned, .unreadable, .elsewhere, .mismatch: self = .downloadAgain
            }
        case is URLError: self = .checkInternet
        case is CocoaError: self = .freeSpace
        default: return nil
        }
    }

    var line: String {
        switch self {
        case .checkInternet: WizardCopy.localDownloadRecovery
        case .useServer: L10n.tr("Choose “Use a server instead” to run your bots on another computer.")
        case .downloadAgain: L10n.tr("Try again later. If it happens again, download %@ from swarmhub.org.", AppConstants.name)
        case .freeSpace: L10n.tr("Check that this Mac has enough free disk space, then try again.")
        case .waitForStart: L10n.tr("It may still be starting. Wait a minute, then try again.")
        case .restartMac: L10n.tr("Restart this Mac, then try again.")
        }
    }
}
