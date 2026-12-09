import Foundation
import Testing
@testable import AgentApp

@Suite struct HerdrRemoteSetupTests {
    private struct Remote {
        let home: URL
        let unit: URL
        let trace: URL

        init(home: URL) throws {
            self.home = home
            unit = home.appendingPathComponent(".config/systemd/user/swarmhub-herdr.service")
            trace = home.appendingPathComponent("trace")
            let bin = home.appendingPathComponent(".local/bin")
            try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
            let commands = [
                "hc": "exit 0",
                "swarmhub-herdr": #"""
                    if [ "$1 $2" = "service run" ]; then
                        printf 'service run\n' >> "$SETUP_TRACE"
                        touch "$SETUP_STARTED"
                    fi
                    """#,
                "curl": #"""
                    if [ "$1" = -s ]; then [ "$SETUP_OCCUPIED" = yes ]
                    elif [ "$SETUP_SYSTEMD" = no ]; then test -f "$SETUP_STARTED"; fi
                    """#,
                "systemctl": #"""
                    printf 'systemctl %s\n' "$*" >> "$SETUP_TRACE"
                    case "$2" in
                        show-environment) test "$SETUP_SYSTEMD" = yes ;;
                        is-active) test -n "$SETUP_OWN_PORT" ;;
                        show)
                            if [ "$5" = MainPID ]; then printf '1234\n'
                            else printf 'SWARMHUB_PORT=%s\n' "$SETUP_OWN_PORT"; fi
                            ;;
                    esac
                    """#,
                "ss": #"printf 'users:(("listener",pid=%s,fd=4))\n' "$SETUP_LISTENER_PID""#,
                "loginctl": #"""
                    printf 'loginctl %s\n' "$*" >> "$SETUP_TRACE"
                    if [ "$1" = show-user ]; then
                        if [ -e "$SETUP_LINGER_FILE" ]; then printf yes; else printf no; fi
                    else
                        [ "$SETUP_CAN_ENABLE" = yes ] && touch "$SETUP_LINGER_FILE"
                    fi
                    """#
            ]
            for (name, command) in commands {
                let executable = bin.appendingPathComponent(name)
                try ("#!/bin/sh\n" + command + "\n").write(to: executable, atomically: true, encoding: .utf8)
                try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: executable.path)
            }
        }

        func setup(occupied: Bool = false, ownPort: Int? = nil, listenerPID: Int = 1234,
                   canEnable: Bool = false, systemd: Bool = true,
                   environmentOverrides: [String: String?] = [:]) throws -> (status: Int32, output: String, stderr: String) {
            let process = Process(), output = Pipe(), errors = Pipe()
            process.executableURL = URL(fileURLWithPath: "/bin/sh")
            process.arguments = ["-c", HerdrRemoteSetup.linuxMoveSetup(port: 8787)]
            var env = [
                "HOME": home.path, "USER": "deployed", "PATH": "/usr/bin:/bin",
                "SETUP_TRACE": trace.path, "SETUP_OCCUPIED": occupied ? "yes" : "no",
                "SETUP_LISTENER_PID": String(listenerPID),
                "SETUP_OWN_PORT": ownPort.map(String.init) ?? "", "SETUP_CAN_ENABLE": canEnable ? "yes" : "no",
                "SETUP_LINGER_FILE": home.appendingPathComponent("linger").path,
                "SETUP_STARTED": home.appendingPathComponent("started").path,
                "SETUP_SYSTEMD": systemd ? "yes" : "no",
                "SWARMHUB_DATA_DIR": home.appendingPathComponent("workspace % state").path,
                "XDG_CONFIG_HOME": home.appendingPathComponent("workspace config").path,
                "DOCKER_CONTEXT": "fixture-context", "DOCKER_HOST": "unix:///fixture.sock",
                "DOCKER_CONFIG": home.appendingPathComponent("docker-config").path,
                "DOCKER_CERT_PATH": home.appendingPathComponent("docker-certs").path
            ]
            for (key, value) in environmentOverrides {
                env[key] = value
            }
            process.environment = env
            process.standardOutput = output
            process.standardError = errors
            try process.run()
            process.waitUntilExit()
            return (process.terminationStatus,
                    String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self),
                    String(decoding: errors.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
        }
    }

    private func withRemote(_ test: (Remote) throws -> Void) throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: home) }
        try test(Remote(home: home))
    }

    private let server = HerdrServer(id: "test", name: "VPS", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "test")

    @Test func verifiesTheCandidateBeforeInstallingOrRepairingAWorkspace() throws {
        try withRemote { remote in
            let fm = FileManager.default
            let bin = remote.home.appendingPathComponent(".local/bin")
            let program = bin.appendingPathComponent("swarmhub-herdr")
            let candidate = remote.home.appendingPathComponent("candidate")
            let healthy = "#!/bin/sh\n[ \"$1 $2\" = 'version --json' ]\n"
            let broken = "#!/bin/sh\nexit 127\n"

            func install(_ contents: String, byteCount: Int? = nil) throws -> Int32 {
                let data = Data(contents.utf8)
                try data.write(to: candidate)
                let input = try FileHandle(forReadingFrom: candidate)
                defer { try? input.close() }
                let process = Process()
                process.executableURL = URL(fileURLWithPath: "/bin/sh")
                process.arguments = ["-c", HerdrRemoteSetup.placeProgram(byteCount: byteCount ?? data.count)]
                process.environment = ["HOME": remote.home.path, "PATH": "/usr/bin:/bin"]
                process.standardInput = input
                process.standardError = FileHandle.nullDevice
                try process.run()
                process.waitUntilExit()
                return process.terminationStatus
            }

            try fm.removeItem(at: program)
            #expect(try install(healthy, byteCount: 1) != 0)
            #expect(!fm.fileExists(atPath: program.path))
            #expect(try install(healthy) == 0)
            #expect(try install(healthy + "# second candidate\n") == 0)
            #expect(try String(contentsOf: program, encoding: .utf8) == healthy)
            try Data(broken.utf8).write(to: program)
            #expect(try install(broken) != 0)
            #expect(try String(contentsOf: program, encoding: .utf8) == broken)
            #expect(try install(healthy) == 0)
            #expect(try String(contentsOf: program, encoding: .utf8) == healthy)

            try fm.removeItem(at: program)
            let missing = remote.home.appendingPathComponent("missing")
            try fm.createSymbolicLink(at: program, withDestinationURL: missing)
            #expect(try install(healthy) != 0)
            #expect(try fm.destinationOfSymbolicLink(atPath: program.path) == missing.path)
            #expect(try fm.contentsOfDirectory(atPath: bin.path).allSatisfy { !$0.hasPrefix(".swarmhub-herdr.") })
        }
    }

    /// A workspace already on the server is updated when the signed release is newer, and kept otherwise.
    @Test func anOlderWorkspaceOnTheServerIsReplacedByTheNewerRelease() throws {
        #expect(HerdrRemoteSetup.installedVersion(#"{"version":"0.2.53","api":1,"target":"x86_64-linux"}"#) == "0.2.53")
        #expect(HerdrRemoteSetup.installedVersion("") == nil && HerdrRemoteSetup.installedVersion(#"{"version":"soon"}"#) == nil)
        #expect(HerdrRemoteSetup.needsUpdate(installed: "0.2.53", latest: "0.2.54") && !HerdrRemoteSetup.needsUpdate(installed: "0.2.54", latest: "0.2.54"))
        #expect(!HerdrRemoteSetup.needsUpdate(installed: "0.3.0", latest: "0.2.54") && HerdrRemoteSetup.needsUpdate(installed: nil, latest: "0.2.54"))
        try withRemote { remote in
            let bin = remote.home.appendingPathComponent(".local/bin")
            let program = bin.appendingPathComponent("swarmhub-herdr")
            try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
            let old = "#!/bin/sh\n[ \"$1 $2\" = 'version --json' ]\n# old\n", new = "#!/bin/sh\n[ \"$1 $2\" = 'version --json' ]\n# new\n"
            try Data(old.utf8).write(to: program)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: program.path)
            func place(_ contents: String, replace: Bool) throws -> Int32 {
                let candidate = remote.home.appendingPathComponent("candidate")
                try Data(contents.utf8).write(to: candidate)
                let input = try FileHandle(forReadingFrom: candidate)
                defer { try? input.close() }
                let process = Process()
                process.executableURL = URL(fileURLWithPath: "/bin/sh")
                process.arguments = ["-c", HerdrRemoteSetup.placeProgram(byteCount: contents.utf8.count, replace: replace)]
                process.environment = ["HOME": remote.home.path, "PATH": "/usr/bin:/bin"]
                process.standardInput = input
                process.standardError = FileHandle.nullDevice
                try process.run(); process.waitUntilExit()
                return process.terminationStatus
            }
            #expect(try place(new, replace: false) == 0 && String(contentsOf: program, encoding: .utf8) == old, "a working program is kept unless it is older")
            #expect(try place(new, replace: true) == 0 && String(contentsOf: program, encoding: .utf8) == new, "an older one gives way")
            #expect(try FileManager.default.contentsOfDirectory(atPath: bin.path).allSatisfy { !$0.hasPrefix(".swarmhub-herdr.") })
        }
    }

    @Test func setupEnablesLingerAfterStartingTheServiceAndRechecksIt() throws {
        try withRemote { remote in
            let setup = try remote.setup(canEnable: true)
            #expect(setup.status == 0, Comment(rawValue: setup.stderr))
            #expect(HerdrRemoteSetup.lingerWarning(in: setup.output, for: server) == nil)
            let trace = try String(contentsOf: remote.trace, encoding: .utf8)
            #expect(trace.contains("""
            systemctl --user enable --now swarmhub-herdr.service
            loginctl show-user deployed -p Linger --value
            loginctl enable-linger deployed
            loginctl show-user deployed -p Linger --value
            """))
            let unit = try String(contentsOf: remote.unit, encoding: .utf8)
            #expect(unit.contains(#"Environment="PATH=%h/.local/bin:%h/.npm-global/bin:%h/.cargo/bin:/usr/local/bin:/usr/bin:/bin""#))
            #expect(unit.contains("ExecStart=%h/.local/bin/swarmhub-herdr service run"))
            #expect(unit.contains("Environment=\"SWARMHUB_DATA_DIR=\(remote.home.path)/workspace %% state\""))
            #expect(unit.contains("Environment=\"XDG_CONFIG_HOME=\(remote.home.path)/workspace config\""))
            #expect(!unit.contains("DOCKER_") && !unit.contains("fixture-context"))
            let retry = try remote.setup(occupied: true, ownPort: 8787)
            #expect(retry.status == 0, Comment(rawValue: retry.stderr))
            #expect(HerdrRemoteSetup.lingerWarning(in: retry.output, for: server) == nil)
            let retryTrace = try String(contentsOf: remote.trace, encoding: .utf8).dropFirst(trace.count)
            #expect(retryTrace.contains("loginctl show-user deployed -p Linger --value"))
            #expect(!retryTrace.contains("loginctl enable-linger"))
        }
    }

    @Test func setupWithoutSystemdStartsTheSameBridgeEntryPoint() throws {
        try withRemote { remote in
            let setup = try remote.setup(systemd: false)
            #expect(setup.status == 0, Comment(rawValue: setup.stderr))
            #expect(!FileManager.default.fileExists(atPath: remote.unit.path))
            let trace = try String(contentsOf: remote.trace, encoding: .utf8)
            #expect(trace.contains("service run"))
            #expect(!trace.contains("systemctl --user enable"))
        }
    }

    @Test func emptyXDGStateHomeFallsBackToDefaultStateDirectory() throws {
        try withRemote { remote in
            let setup = try remote.setup(
                environmentOverrides: ["SWARMHUB_DATA_DIR": nil, "XDG_STATE_HOME": ""]
            )
            #expect(setup.status == 0, Comment(rawValue: setup.stderr))
            let unit = try String(contentsOf: remote.unit, encoding: .utf8)
            #expect(unit.contains("Environment=\"SWARMHUB_DATA_DIR=\(remote.home.path)/.local/state/swarmhub-herdr\""))
        }
    }

    @Test func disabledLingerReturnsTheWarningShownInTheMoveSheet() throws {
        try withRemote { remote in
            let setup = try remote.setup()
            #expect(setup.status == 0, Comment(rawValue: setup.stderr))
            #expect(setup.output.contains("SWARMHUB_LINGER=disabled"))
            let warning = try #require(HerdrRemoteSetup.lingerWarning(in: setup.output, for: server))
            #expect(warning.contains("last SSH session") && warning.contains("reboot"))
            #expect(warning.contains("sudo loginctl enable-linger -- deployed"))
            #expect(HerdrRemoteSetup.lingerWarning(in: "echo SWARMHUB_LINGER=disabled", for: server) == nil)
        }
    }

    @Test func retryUpgradesTheExistingUnitAndRejectsAnUnrelatedListener() throws {
        try withRemote { remote in
            try FileManager.default.createDirectory(at: remote.unit.deletingLastPathComponent(), withIntermediateDirectories: true)
            let legacy = "[Service]\nEnvironment=SWARMHUB_PORT=8787\n"
            try legacy.write(to: remote.unit, atomically: true, encoding: .utf8)
            let conflict = try remote.setup(occupied: true, ownPort: 9878)
            #expect(conflict.status == 1 && conflict.stderr.contains("Port 8787 is already in use"))
            let unrelated = try remote.setup(occupied: true, ownPort: 8787, listenerPID: 4321)
            #expect(unrelated.status == 1 && unrelated.stderr.contains("Port 8787 is already in use"))
            let retry = try remote.setup(occupied: true, ownPort: 8787)
            #expect(retry.status == 0, Comment(rawValue: retry.stderr))
            #expect(try String(contentsOf: remote.unit, encoding: .utf8) == legacy)
            let dropIn = URL(fileURLWithPath: remote.unit.path + ".d/10-swarmhub-path.conf")
            #expect(try String(contentsOf: dropIn, encoding: .utf8).contains("PATH=%h/.local/bin:"))
        }
    }

    @Test func tailscaleStatusAndServeScriptsExecuteCleanlyWithFakeTailscale() throws {
        try withRemote { remote in
            let bin = remote.home.appendingPathComponent("fake-ts-bin")
            try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
            let ts = bin.appendingPathComponent("tailscale")
            let log = remote.home.appendingPathComponent("ts.log")
            let script = #"""
            #!/bin/sh
            printf '%s\n' "$*" >> "$FAKE_TS_LOG"
            if [ "$1" = status ]; then
                printf '{"BackendState":"Running","Self":{"DNSName":"Demo.Tail99.ts.net."}}\n'
                exit 0
            fi
            if [ "$1" = serve ]; then
                exit 0
            fi
            exit 1
            """#
            try script.write(to: ts, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: ts.path)

            func run(_ body: String) throws -> (status: Int32, output: String) {
                let process = Process(), out = Pipe()
                process.executableURL = URL(fileURLWithPath: "/bin/sh")
                process.arguments = ["-c", body]
                process.environment = [
                    "HOME": remote.home.path,
                    "PATH": "\(bin.path):/usr/bin:/bin",
                    "FAKE_TS_LOG": log.path,
                ]
                process.standardOutput = out
                process.standardError = FileHandle.nullDevice
                try process.run()
                process.waitUntilExit()
                return (process.terminationStatus, String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
            }

            let statusRun = try run(HerdrRemoteSetup.tailscaleStatusScript())
            #expect(statusRun.status == 0)
            #expect(HerdrRemoteSetup.parseTailscaleStatus(statusRun.output) == .ready(dnsName: "demo.tail99.ts.net"))

            let serveScript = try #require(HerdrRemoteSetup.tailscaleServeScript(port: 8787))
            let serveRun = try run(serveScript)
            #expect(serveRun.status == 0)
            #expect(HerdrRemoteSetup.tailscaleServeProblem(in: serveRun.output, serverName: "VPS") == nil)
            let recorded = try String(contentsOf: log, encoding: .utf8)
            #expect(recorded.contains("serve --bg --https=8444 http://127.0.0.1:8787"))
        }
    }

    @Test func persistRemoteHostScriptMergesLinuxDropInAndRestartsService() throws {
        try withRemote { remote in
            let bin = remote.home.appendingPathComponent("fake-persist-bin")
            try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
            let trace = remote.home.appendingPathComponent("persist.trace")
            let fakes: [String: String] = [
                "uname": "printf 'Linux\\n'",
                "curl": "exit 0",
                "systemctl": #"""
                    printf 'systemctl %s\n' "$*" >> "$PERSIST_TRACE"
                    if [ "$2" = show ]; then
                        printf 'SWARMHUB_PORT=8787 SWARMHUB_REMOTE_HOSTS=existing.ts.net:8444\n'
                    fi
                    exit 0
                    """#,
            ]
            for (name, body) in fakes {
                let exe = bin.appendingPathComponent(name)
                try ("#!/bin/sh\n" + body + "\n").write(to: exe, atomically: true, encoding: .utf8)
                try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: exe.path)
            }

            let persistScript = try #require(HerdrRemoteSetup.persistRemoteHostScript(remoteHost: "mybox.tail123.ts.net:8444", port: 8787))

            func runPersist() throws -> (status: Int32, output: String) {
                let process = Process(), out = Pipe()
                process.executableURL = URL(fileURLWithPath: "/bin/sh")
                process.arguments = ["-c", persistScript]
                process.environment = [
                    "HOME": remote.home.path,
                    "PATH": "\(bin.path):/usr/bin:/bin",
                    "PERSIST_TRACE": trace.path,
                ]
                process.standardOutput = out
                process.standardError = FileHandle.nullDevice
                try process.run()
                process.waitUntilExit()
                return (process.terminationStatus, String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
            }

            let missingUnit = try runPersist()
            #expect(missingUnit.status == 0)
            #expect(missingUnit.output.contains("SWARMHUB_SERVICE_MANUAL_RESTART"))

            try FileManager.default.createDirectory(at: remote.unit.deletingLastPathComponent(), withIntermediateDirectories: true)
            try "[Service]\nEnvironment=SWARMHUB_PORT=8787\n".write(to: remote.unit, atomically: true, encoding: .utf8)

            let first = try runPersist()
            #expect(first.status == 0)
            #expect(HerdrRemoteSetup.persistRemoteHostProblem(in: first.output, remoteHost: "mybox.tail123.ts.net:8444", serverName: "VPS") == nil)
            let dropIn = URL(fileURLWithPath: remote.unit.path + ".d/20-swarmhub-remote-hosts.conf")
            let expectedDropIn = "[Service]\nEnvironment=SWARMHUB_REMOTE_HOSTS=existing.ts.net:8444,mybox.tail123.ts.net:8444\n"
            #expect(try String(contentsOf: dropIn, encoding: .utf8) == expectedDropIn)

            let second = try runPersist()
            #expect(second.status == 0)
            #expect(try String(contentsOf: dropIn, encoding: .utf8) == expectedDropIn, "re-running does not duplicate the host")

            let recordedTrace = try String(contentsOf: trace, encoding: .utf8)
            #expect(recordedTrace.contains("systemctl --user daemon-reload"))
            #expect(recordedTrace.contains("systemctl --user restart swarmhub-herdr.service"))
        }
    }
}
