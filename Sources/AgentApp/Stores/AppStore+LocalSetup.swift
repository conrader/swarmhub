import AppKit
import Foundation

/// "This Mac" as a place bots run: the app gets the SwarmHub service from the signed release, checks it, and has it
/// set this Mac up (`HerdrLocalService`). Its AIs are installed and signed in on the wizard's "Your AIs" step, as on
/// any server (`SetupAIs.swift`).
extension AppStore {
    /// The service program on this Mac. A check names scratch folders and a job name of its own through the app's
    /// environment, which the program inherits.
    /// A development launch that calls another folder home (for a store of its own) names the person's real home in
    /// `SWARMHUB_SERVICE_HOME`, so this Mac is set up where its AI programs are signed in.
    var localService: HerdrLocalService {
        var service = HerdrLocalService()
        if let home = ProcessInfo.processInfo.environment["SWARMHUB_SERVICE_HOME"], home.hasPrefix("/") { service.home = home }
        return service
    }

    /// Gets this Mac ready to run bots. The service program is fetched only when it is not here yet, and is put in
    /// place only after its signature and digest were checked against the release key (`WorkspaceRelease`). The
    /// program then does the rest: Herdr Core when it is missing, the access key, the starter templates, and the job
    /// that starts it now and at every login.
    /// `answerFirstTime`: the person left "answer my AIs' first questions" on.
    func setUpThisMac(port: Int, answerFirstTime: Bool, retryInstall: Bool = false,
                     progress: @escaping @MainActor (HerdrLocalSetup.Step) -> Void) async throws -> HerdrLocalReport {
        // One server: This Mac's own program is fetched, replaced or installed only while This Mac is THE server.
        guard thisMacIsTheServer else {
            throw HerdrLocalFailure(kind: HerdrOneServer.notTheServerKind, message: "This Mac's own server isn't used: your bots run on \(theHerdrServer.name).")
        }
        guard !localServiceSetupInProgress else {
            throw HerdrLocalFailure(kind: "setup_busy", message: "Setup on this Mac is still running. Try again when it finishes.")
        }
        localServiceSetupInProgress = true
        defer { localServiceSetupInProgress = false }
        let service = localService
        progress(.checkingRelease)
        if !service.hasVerifiedProgram() {
            let release = try await WorkspaceRelease.latest()
            if !service.matchesInstalledProgram(release) {
                let program = try await release.downloadProgram(for: HerdrLocalService.target, verifying: { progress(.verifying) }) {
                    progress(.fetching($0))
                }
                try Task.checkCancellation()
                try service.place(program)
            }
            service.rememberVerifiedProgram(release)
        }
        try Task.checkCancellation()
        if retryInstall {
            progress(.checkingConnection)
            let status = try? await service.status(port: port)
            try Task.checkCancellation()
            if let status, status.service.answers, status.core.running { return status }
        }
        // Fetching Herdr Core can still be stopped; from the moment its command is here, the service itself is set up.
        progress(service.hasCore ? .installing : .fetchingCore)
        let watch: Task<Void, any Error>? = service.hasCore ? nil : Task { @MainActor in
            while !service.hasCore { try await Task.sleep(for: .milliseconds(250)) }
            try Task.checkCancellation()
            progress(.installing)
        }
        defer { watch?.cancel() }
        let started = ContinuousClock.now
        do { return try await service.install(port: port, answerFirstTime: answerFirstTime) }
        catch let failure as HerdrLocalFailure where failure.kind == "not_started" {
            // A service program from before `startLimitSeconds` gives up earlier: the rest of the time is waited here.
            progress(.checkingConnection)
            guard let ready = try await service.waitUntilReady(port: port, until: started + .seconds(HerdrLocalService.startLimitSeconds)) else { throw failure }
            return ready
        }
        catch let failure as HerdrLocalFailure where failure.kind == "port_busy" { throw HerdrLocalFailure(kind: failure.kind, message: WizardCopy.portBusy(port)) }
    }

    /// What the service on this Mac says is installed; nil when the app did not put a service here.
    func localReport(port: Int?) async -> HerdrLocalReport? {
        let service = localService
        return service.isPlaced ? try? await service.status(port: port) : nil
    }

    /// The lines of a file that opens `agent`'s terminal on this Mac: Herdr Core's own viewer, in Terminal. The
    /// person answers there; closing the window leaves the AI running.
    nonisolated static func terminalScript(core: String, address: String, name: String, environment: [String: String]) -> String {
        func quoted(_ text: String) -> String { "'" + text.replacingOccurrences(of: "'", with: "'\"'\"'") + "'" }
        let carried = ["HC_SESSION", "HC_SOCKET", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR"].compactMap { key in
            environment[key].flatMap { $0.isEmpty ? nil : "export \(key)=\(quoted($0))" }
        }
        return (["#!/bin/sh", "# Opens \(name)'s own window so you can answer its question. Close the window when you are done."] + carried
                + ["exec \(quoted(core)) attach \(quoted(address))"]).joined(separator: "\n") + "\n"
    }

    /// Writes `script` as a file only this account can read and run, and opens it in Terminal.
    @discardableResult func openInTerminal(script: String, name: String) -> Bool {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("\(AppConstants.name)-answers", isDirectory: true)
        let file = folder.appendingPathComponent("Answer \(name.filter { $0.isLetter || $0.isNumber || $0 == " " }).command")
        do {
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            try script.write(to: file, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: file.path)
        } catch { return false }
        return ExternalLink.open(file)
    }

    /// Stops the service on this Mac and removes what setting it up installed. Conversations and Herdr Core stay.
    func removeLocalService() async throws -> HerdrLocalRemoval { try await localService.remove() }
}
