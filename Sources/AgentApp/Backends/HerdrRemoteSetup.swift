import Foundation

extension HerdrClient {
    struct RemoteHostsResponse: Decodable, Sendable, Equatable {
        let remoteHosts: [String]
    }

    /// Persists one allowed remote host (`host:port`) in the workspace so phone pairing takes effect immediately.
    func addRemoteHost(_ host: String) async throws -> [String] {
        let answer: RemoteHostsResponse = try await post("/api/remote-hosts", ["host": host])
        return answer.remoteHosts
    }
}

extension AppStore {
    /// Installs a signed workspace build for the SSH account, then uses the service's own setup commands.
    func installHerdrWorkspace(_ server: HerdrServer, progress: (String) -> Void = { _ in }) async throws -> String? {
        progress(WizardCopy.checkingRemote)
        let password = herdrTunnels.password(for: server)
        let platform = try await HerdrTunnel.run("uname -s && uname -m", on: server, password: password)
        let target: String
        let mac: Bool
        switch platform {
        case "Darwin\narm64": target = "aarch64-macos"; mac = true
        case "Darwin\nx86_64": target = "x86_64-macos"; mac = true
        case "Linux\nx86_64": target = "x86_64-linux"; mac = false
        case "Linux\naarch64": target = "aarch64-linux"; mac = false
        default: throw BackendError.unavailable("Automatic setup is unavailable for this server’s operating system or processor.")
        }

        let answer = try await HerdrTunnel.run(
            #""$HOME/.local/bin/swarmhub-herdr" version --json 2>/dev/null || :"#, on: server, password: password
        )
        let installed = HerdrRemoteSetup.installedVersion(answer)
        // A program already there is kept unless the signed release is newer: then it is replaced before it starts.
        var release: WorkspaceRelease?
        if installed == nil {
            progress(WizardCopy.checkingRemoteRelease)
            release = try await WorkspaceRelease.latest()
        } else if let latest = try? await WorkspaceRelease.latest(), HerdrRemoteSetup.needsUpdate(installed: installed, latest: latest.manifest.version) {
            release = latest
        }
        if let release {
            let program = try await release.downloadProgram(for: target, verifying: {
                progress(WizardCopy.verifyingRemoteDownload)
            }) { transfer in
                progress(WizardCopy.remoteDownload(transfer))
            }
            try Task.checkCancellation()

            // Use a file on stdin so the program never appears in process arguments or in a remote command.
            let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false,
                                                    attributes: [.posixPermissions: 0o700])
            defer { try? FileManager.default.removeItem(at: folder) }
            let file = folder.appendingPathComponent("workspace")
            try program.write(to: file)
            let input = try FileHandle(forReadingFrom: file)
            defer { try? input.close() }
            progress(installed == nil ? WizardCopy.sendingRemote : WizardCopy.updatingRemote)
            _ = try await HerdrTunnel.run(HerdrRemoteSetup.placeProgram(byteCount: program.count, replace: installed != nil), on: server,
                                          password: password, timeout: .seconds(180), standardInput: input)
        }

        // Stopped before anything was sent: the server is left as it was.
        if release == nil { try Task.checkCancellation() }
        progress(WizardCopy.startingRemote)
        if mac {
            _ = try await HerdrTunnel.run(#"""
                "$HOME/.local/bin/swarmhub-herdr" service install --port \#(server.port)
                """#, on: server, password: password, timeout: .seconds(300))
            return nil
        }
        let output = try await HerdrTunnel.run(HerdrRemoteSetup.linuxMoveSetup(port: server.port), on: server,
                                               password: password, timeout: .seconds(300))
        return HerdrRemoteSetup.lingerWarning(in: output, for: server)
    }

    /// Runs a guided non-interactive Docker prep step over SSH for a fresh Linux server.
    func prepareBrowserBoxDocker(on server: HerdrServer, status: HerdrClient.BrowserBoxServer) async throws -> String {
        guard server.kind == .ssh else {
            throw BackendError.unavailable("Automatic Docker preparation is available for SSH servers.")
        }
        guard let script = HerdrRemoteSetup.dockerPrepScript(for: status.diagnosis, socketPath: status.socket, workspaceUser: status.user) else {
            throw BackendError.unavailable("Automatic preparation is unavailable for this Docker endpoint or workspace user. Follow the guidance below on \(server.name), then click Check again.")
        }
        let password = herdrTunnels.password(for: server)
        let output = try await HerdrTunnel.run(script, on: server, password: password, timeout: .seconds(300))
        let lines = Set(output.split(whereSeparator: \.isNewline).map(String.init))
        if lines.contains("SWARMHUB_DOCKER_NEEDS_SUDO") {
            throw BackendError.unavailable("Passwordless sudo is not enabled on \(server.name). Copy and run the command below on \(server.name), then click Check again.")
        }
        if lines.contains("SWARMHUB_DOCKER_UNSUPPORTED_OS") {
            // A current workspace on a Mac sets this up itself (`installsItself`), so only an older one gets here.
            throw BackendError.unavailable(HerdrRemoteSetup.macNeedsNoPrep(server.name))
        }
        if lines.contains("SWARMHUB_DOCKER_USER_MISSING") || lines.contains("SWARMHUB_DOCKER_USER_MISMATCH") {
            throw BackendError.unavailable("The workspace service owner could not be verified on \(server.name). Copy and run the command below on \(server.name), then click Check again.")
        }
        if lines.contains("SWARMHUB_DOCKER_NEEDS_RESTART") {
            throw BackendError.unavailable("Added the workspace user to the docker group on \(server.name), but immediate socket ACL access could not be applied. Restart the workspace user session on \(server.name), then click Check again.")
        }
        if lines.contains("SWARMHUB_DOCKER_MANUAL_INSTALL") {
            throw BackendError.unavailable("Automatic Docker installation requires apt-get, dnf, or yum on \(server.name). Install Docker using the server’s package manager, then click Check again.")
        }
        if lines.contains("SWARMHUB_DOCKER_STILL_UNAVAILABLE") {
            throw BackendError.unavailable("Updated Docker access on \(server.name), but Docker still did not answer. Check the Docker daemon on \(server.name), then click Check again.")
        }
        return "Docker preparation completed on \(server.name)."
    }

    /// Configures Tailscale Serve and registers `<dns>:8444` as an allowed remote host on a local or SSH server.
    func enablePhonePairing(on server: HerdrServer, progress: @MainActor (String) -> Void = { _ in }) async throws -> String {
        guard PhonePairing.canAutoSetup(server) else {
            throw BackendError.unavailable("Automatic iPhone setup is available for this Mac and SSH servers. Use the manual instructions below for address-only servers.")
        }

        func runScript(_ script: String, timeout: Duration = .seconds(60)) async throws -> String {
            switch server.kind {
            case .local:
                return try await HerdrRemoteSetup.runLocalShell(script, timeout: timeout)
            case .ssh:
                let password = herdrTunnels.password(for: server)
                return try await HerdrTunnel.run(script, on: server, password: password, timeout: timeout)
            case .address:
                throw BackendError.unavailable("Automatic iPhone setup is unavailable for address-only servers.")
            }
        }

        progress("Checking Tailscale on \(server.name)…")
        let statusOutput = try await runScript(HerdrRemoteSetup.tailscaleStatusScript(), timeout: .seconds(30))
        let dnsName: String
        switch HerdrRemoteSetup.parseTailscaleStatus(statusOutput) {
        case .ready(let found):
            dnsName = found
        case .notInstalled:
            throw BackendError.unavailable("Tailscale is not installed on \(server.name). Install Tailscale and sign in, then try again.")
        case .needsLogin:
            throw BackendError.unavailable("Tailscale is not signed in on \(server.name). Sign in to Tailscale on the server, then try again.")
        case .notRunning:
            throw BackendError.unavailable("Tailscale is not running on \(server.name). Start Tailscale on the server, then try again.")
        case .missingDNSName:
            throw BackendError.unavailable("MagicDNS is not enabled for \(server.name) on your Tailscale network. Enable MagicDNS and HTTPS certificates in the Tailscale admin console, then try again.")
        case .failed(let detail):
            throw BackendError.unavailable("Couldn’t check Tailscale on \(server.name). \(detail)")
        }

        let remoteHost = "\(dnsName):\(PhonePairing.servePort)"

        progress("Configuring Tailscale Serve on \(server.name)…")
        guard let serveScript = HerdrRemoteSetup.tailscaleServeScript(port: server.port) else {
            throw BackendError.unavailable("The server port (\(server.port)) is not valid for Tailscale Serve.")
        }
        let serveOutput = try await runScript(serveScript, timeout: .seconds(45))
        if let problem = HerdrRemoteSetup.tailscaleServeProblem(in: serveOutput, serverName: server.name) {
            throw BackendError.unavailable(problem)
        }

        progress("Enabling iPhone access on \(server.name)…")
        let client = try herdrClient(for: server)
        do {
            _ = try await client.addRemoteHost(remoteHost)
            return remoteHost
        } catch HerdrClient.Failure.http(let status, _) where status == 404 || status == 405 {
            // Older workspace binary without POST /api/remote-hosts: persist SWARMHUB_REMOTE_HOSTS in the
            // systemd user drop-in or launchd plist and restart the service cleanly.
        }

        progress("Updating workspace service on \(server.name)…")
        let label = server.kind == .local ? (localService.label ?? HerdrRemoteSetup.defaultLaunchdLabel) : HerdrRemoteSetup.defaultLaunchdLabel
        guard let persistScript = HerdrRemoteSetup.persistRemoteHostScript(remoteHost: remoteHost, port: server.port, launchdLabel: label) else {
            throw BackendError.unavailable("Couldn’t prepare the workspace service update for \(remoteHost).")
        }
        let persistOutput = try await runScript(persistScript, timeout: .seconds(120))
        if let problem = HerdrRemoteSetup.persistRemoteHostProblem(in: persistOutput, remoteHost: remoteHost, serverName: server.name) {
            throw BackendError.unavailable(problem)
        }
        return remoteHost
    }
}

enum HerdrRemoteSetup {
    /// The version `swarmhub-herdr version --json` printed; nil when nothing usable answered.
    static func installedVersion(_ answer: String) -> String? {
        struct Info: Decodable { let version: String }
        guard let info = try? JSONDecoder().decode(Info.self, from: Data(answer.utf8)), SemanticVersion(info.version) != nil else { return nil }
        return info.version
    }

    /// Whether the program on the server is older than the signed release.
    static func needsUpdate(installed: String?, latest: String) -> Bool {
        guard let installed = installed.flatMap(SemanticVersion.init), let latest = SemanticVersion(latest) else { return installed == nil }
        return latest > installed
    }

    /// Execute the verified download on its destination before installing it. A prior release can have the
    /// right CPU architecture and executable bit but depend on a newer system library. `replace`: a working program
    /// already there is an older release and gives way to this one; otherwise a working program is kept.
    static func placeProgram(byteCount: Int, replace: Bool = false) -> String {
        #"""
        set -eu
        umask 077
        bin="$HOME/.local/bin"
        program="$bin/swarmhub-herdr"
        mkdir -p "$bin"
        draft=$(mktemp "$bin/.swarmhub-herdr.XXXXXX")
        trap 'rm -f "$draft"' EXIT
        cat > "$draft"
        test "$(wc -c < "$draft" | tr -d ' ')" = "\#(byteCount)"
        chmod 700 "$draft"
        "$draft" version --json >/dev/null
        if [ "\#(replace ? "yes" : "no")" = no ] && "$program" version --json >/dev/null 2>&1; then exit 0; fi
        if [ -L "$program" ]; then
            echo "The workspace path is a symbolic link to an unavailable program. Check $program and retry." >&2
            exit 1
        elif [ -f "$program" ]; then
            mv -f "$draft" "$program"
        else
            ln "$draft" "$program" || "$program" version --json >/dev/null
        fi
        """#
    }

    static func lingerWarning(in output: String, for server: HerdrServer) -> String? {
        let lines = output.split(whereSeparator: \.isNewline)
        guard lines.contains("SWARMHUB_LINGER=disabled") else { return nil }
        let prefix = "SWARMHUB_LINGER_USER="
        let reportedUser = lines.last { $0.hasPrefix(prefix) }.map { String($0.dropFirst(prefix.count)) }
        let user = [reportedUser, server.sshUser].compactMap { $0 }.first { !$0.isEmpty && HerdrTunnel.isSafe(user: $0) } ?? "<user>"
        return "Bots on \(server.name) may stop when the last SSH session closes and may not start at reboot. To keep them running, run sudo loginctl enable-linger -- \(user) on the server."
    }

    static func linuxMoveSetup(port: Int) -> String {
        #"""
        set -eu
        umask 077
        export PATH="$HOME/.local/bin:$HOME/.npm-global/bin:$HOME/.cargo/bin:$PATH"
        url="http://127.0.0.1:\#(port)/"
        unit_name=swarmhub-herdr.service
        systemd_user=no
        unit_config="$HOME/.config"
        if command -v systemctl >/dev/null 2>&1 && manager_env=$(systemctl --user show-environment 2>/dev/null); then
            systemd_user=yes
            manager_config=$(printf '%s\n' "$manager_env" | sed -n 's/^XDG_CONFIG_HOME=//p')
            case "$manager_config" in
                /*) unit_config="$manager_config" ;;
                "") ;;
                *) echo "Could not read the systemd user manager's XDG_CONFIG_HOME. Install the user unit from that manager's environment." >&2; exit 1 ;;
            esac
        fi
        if curl -s --max-time 2 "$url" >/dev/null; then
            own_service=no
            if [ "$systemd_user" = yes ] && systemctl --user is-active --quiet "$unit_name"; then
                case " $(systemctl --user show "$unit_name" -p Environment --value) " in
                    *" SWARMHUB_PORT=\#(port) "*) own_service=yes ;;
                esac
                if [ "$own_service" = yes ] && command -v ss >/dev/null 2>&1; then
                    pid=$(systemctl --user show "$unit_name" -p MainPID --value)
                    if ! ss -H -ltnp "sport = :\#(port)" | grep -Fq "pid=$pid,"; then own_service=no; fi
                fi
            fi
            if [ "$own_service" = no ]; then
                echo "Port \#(port) is already in use on this server. Check the existing service or choose a different port." >&2
                exit 1
            fi
        fi
        if ! command -v hc >/dev/null 2>&1; then
            installer=$(mktemp)
            trap 'rm -f "$installer"' EXIT
            curl -fsSL https://releases.herdr.dev/core/install.sh -o "$installer"
            sh "$installer" >/dev/null
            command -v hc >/dev/null 2>&1 || { echo "Herdr Core was not found on the server after setup." >&2; exit 1; }
        fi

        case "${XDG_CONFIG_HOME:-}" in
            /*) ;;
            *) XDG_CONFIG_HOME="$HOME/.config" ;;
        esac
        if [ "${SWARMHUB_DATA_DIR+x}" != x ]; then
            state_root="${XDG_STATE_HOME:-$HOME/.local/state}"
            case "$state_root" in
                /*) SWARMHUB_DATA_DIR="$state_root/swarmhub-herdr" ;;
                *) echo "XDG_STATE_HOME must be an absolute workspace state path." >&2; exit 1 ;;
            esac
        fi
        case "$SWARMHUB_DATA_DIR" in
            /*) ;;
            *) echo "SWARMHUB_DATA_DIR must be an absolute workspace path." >&2; exit 1 ;;
        esac
        export XDG_CONFIG_HOME SWARMHUB_DATA_DIR
        config="$XDG_CONFIG_HOME/swarmhub-herdr"
        mkdir -p "$config"
        # Register only installed programs. The service preserves existing templates.
        for ai in claude codex opencode gemini antigravity; do
            "$HOME/.local/bin/swarmhub-herdr" service add-ai "$ai" > /dev/null 2>&1 || :
        done

        unit="$unit_config/systemd/user/$unit_name"
        service_pid=
        if [ "$systemd_user" = yes ]; then
            service_path='Environment="PATH=%h/.local/bin:%h/.npm-global/bin:%h/.cargo/bin:/usr/local/bin:/usr/bin:/bin"'
            if [ ! -e "$unit" ]; then
                systemd_env_value() {
                    printf '%s' "$1" | LC_ALL=C sed 's/[\\"]/\\&/g; s/%/%%/g'
                }
                for workspace_path in "$XDG_CONFIG_HOME" "$SWARMHUB_DATA_DIR"; do
                    if printf '%s' "$workspace_path" | LC_ALL=C grep -q '[[:cntrl:]]' ||
                       [ "$(printf '%s' "$workspace_path" | wc -l)" -ne 0 ]; then
                        echo "Workspace paths in the systemd service cannot contain control characters." >&2
                        exit 1
                    fi
                done
                service_config=$(systemd_env_value "$XDG_CONFIG_HOME")
                service_data=$(systemd_env_value "$SWARMHUB_DATA_DIR")
                mkdir -p "$(dirname "$unit")"
                (set -C; cat > "$unit" <<SERVICE
        [Unit]
        Description=SwarmHub Herdr workspace

        [Service]
        ExecStart=%h/.local/bin/swarmhub-herdr service run
        Environment=SWARMHUB_PORT=\#(port)
        Environment="XDG_CONFIG_HOME=$service_config"
        Environment="SWARMHUB_DATA_DIR=$service_data"
        $service_path
        Restart=on-failure

        [Install]
        WantedBy=default.target
        SERVICE
                )
            elif ! grep -Fxq "$service_path" "$unit"; then
                # Upgrade the old unit without editing its contents or interrupting running bots.
                mkdir -p "$unit.d"
                printf '[Service]\n%s\n' "$service_path" > "$unit.d/10-swarmhub-path.conf"
            fi
            systemctl --user daemon-reload
            systemctl --user enable --now "$unit_name" >/dev/null
            if [ "$(loginctl show-user "$USER" -p Linger --value 2>/dev/null || true)" != yes ]; then
                loginctl enable-linger "$USER" 2>/dev/null || true
                if [ "$(loginctl show-user "$USER" -p Linger --value 2>/dev/null || true)" != yes ]; then
                    printf 'SWARMHUB_LINGER=disabled\nSWARMHUB_LINGER_USER=%s\n' "$USER"
                fi
            fi
        else
            SWARMHUB_PORT=\#(port) nohup "$HOME/.local/bin/swarmhub-herdr" service run </dev/null >>"$config/ssh-setup.log" 2>&1 &
            service_pid=$!
        fi
        deadline=$(( $(date +%s) + \#(HerdrLocalService.startLimitSeconds) ))
        while [ "$(date +%s)" -lt "$deadline" ]; do
            if curl -fsS --max-time 1 "$url" >/dev/null 2>&1; then exit 0; fi
            if [ -n "$service_pid" ] && ! kill -0 "$service_pid" 2>/dev/null; then
                echo "The workspace stopped during startup. Check $config/ssh-setup.log on the server and retry." >&2
                exit 1
            fi
            sleep 1
        done
        echo "SwarmHub did not start. Check the user service logs on the server and retry." >&2
        exit 1
        """#
    }

    /// The Linux preparation reached a Mac: its workspace is older than the one that sets the browser up by itself.
    static func macNeedsNoPrep(_ name: String) -> String {
        "On a Mac, SwarmHub sets up what the browser needs by itself. Update the workspace on \(name), click Check again, then turn on Browser Box."
    }

    static func standardDockerSocketPath(_ path: String?) -> String? {
        switch path {
        case "/var/run/docker.sock": "/var/run/docker.sock"
        case "/run/docker.sock": "/run/docker.sock"
        default: nil
        }
    }

    static func isSafeWorkspaceUser(_ user: String?) -> String? {
        guard let user, !user.isEmpty, user.count <= 64,
              user.range(of: #"\A[A-Za-z0-9._-]+\z"#, options: .regularExpression) != nil else { return nil }
        return user
    }

    /// Locally generated, shell-safe command shown and copied in Settings → Servers for Linux SSH hosts
    /// (never copied verbatim from server text, and omitted for local macOS workspaces).
    static func manualDockerPrepCommand(for diagnosis: HerdrClient.BrowserBoxServer.Diagnosis, socketPath: String? = nil, workspaceUser: String? = nil, serverKind: HerdrServer.Kind = .ssh) -> String? {
        guard serverKind == .ssh else { return nil }
        switch diagnosis {
        case .permissionDenied:
            guard let sock = standardDockerSocketPath(socketPath),
                  let user = isSafeWorkspaceUser(workspaceUser) else { return nil }
            return "[ ! -L \(sock) ] && [ -S \(sock) ] && sudo usermod -aG docker \(user) && sudo setfacl -m u:\(user):rw \(sock)"
        case .daemonNotRunning:
            guard standardDockerSocketPath(socketPath) != nil else { return nil }
            return "sudo systemctl enable --now docker"
        case .notInstalled:
            if let user = isSafeWorkspaceUser(workspaceUser) {
                return "sudo apt-get update && sudo apt-get install -y docker.io && sudo systemctl enable --now docker && sudo usermod -aG docker \(user)"
            }
            return "sudo apt-get update && sudo apt-get install -y docker.io && sudo systemctl enable --now docker"
        default:
            return nil
        }
    }

    static func dockerPrepScript(for diagnosis: HerdrClient.BrowserBoxServer.Diagnosis, socketPath: String? = nil, workspaceUser: String? = nil) -> String? {
        switch diagnosis {
        case .permissionDenied:
            guard let sock = standardDockerSocketPath(socketPath),
                  let user = isSafeWorkspaceUser(workspaceUser) else { return nil }
            return #"""
            set -eu
            if [ "$(uname -s)" != Linux ]; then printf 'SWARMHUB_DOCKER_UNSUPPORTED_OS\n'; exit 0; fi
            sock='\#(sock)'
            target='\#(user)'
            if [ "$(id -un)" != "$target" ]; then printf 'SWARMHUB_DOCKER_USER_MISMATCH\n'; exit 0; fi
            if ! sudo -n true 2>/dev/null; then printf 'SWARMHUB_DOCKER_NEEDS_SUDO\n'; exit 0; fi
            if [ -L "$sock" ] || [ ! -S "$sock" ]; then printf 'SWARMHUB_DOCKER_STILL_UNAVAILABLE\n'; exit 0; fi
            sudo -n usermod -aG docker "$target"
            acl_applied=no
            if command -v setfacl >/dev/null 2>&1; then
                if sudo -n setfacl -m "u:${target}:rw" "$sock" 2>/dev/null; then acl_applied=yes; fi
            fi
            if [ "$acl_applied" = no ]; then printf 'SWARMHUB_DOCKER_NEEDS_RESTART\n'; fi
            """#
        case .daemonNotRunning:
            guard let sock = standardDockerSocketPath(socketPath) else { return nil }
            return #"""
            set -eu
            if [ "$(uname -s)" != Linux ]; then printf 'SWARMHUB_DOCKER_UNSUPPORTED_OS\n'; exit 0; fi
            sock='\#(sock)'
            if systemctl --user start docker >/dev/null 2>&1 && systemctl --user is-active --quiet docker 2>/dev/null; then
                if DOCKER_HOST="unix://$sock" docker info >/dev/null 2>&1; then exit 0; fi
            fi
            if ! sudo -n true 2>/dev/null; then printf 'SWARMHUB_DOCKER_NEEDS_SUDO\n'; exit 0; fi
            sudo -n systemctl enable --now docker
            if [ -L "$sock" ] || [ ! -S "$sock" ] || ! sudo -n DOCKER_HOST="unix://$sock" docker info >/dev/null 2>&1; then
                printf 'SWARMHUB_DOCKER_STILL_UNAVAILABLE\n'
            fi
            """#
        case .notInstalled:
            guard let user = isSafeWorkspaceUser(workspaceUser) else { return nil }
            return #"""
            set -eu
            if [ "$(uname -s)" != Linux ]; then printf 'SWARMHUB_DOCKER_UNSUPPORTED_OS\n'; exit 0; fi
            target='\#(user)'
            if [ "$(id -un)" != "$target" ]; then printf 'SWARMHUB_DOCKER_USER_MISMATCH\n'; exit 0; fi
            if ! sudo -n true 2>/dev/null; then printf 'SWARMHUB_DOCKER_NEEDS_SUDO\n'; exit 0; fi
            if ! command -v docker >/dev/null 2>&1; then
                log=$(mktemp)
                trap 'rm -f "$log"' EXIT
                if command -v apt-get >/dev/null 2>&1; then
                    if ! (sudo -n apt-get update && sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y docker.io) >"$log" 2>&1; then
                        tail -n 20 "$log" >&2
                        exit 1
                    fi
                elif command -v dnf >/dev/null 2>&1; then
                    if ! sudo -n dnf install -y docker >"$log" 2>&1; then
                        tail -n 20 "$log" >&2
                        exit 1
                    fi
                elif command -v yum >/dev/null 2>&1; then
                    if ! sudo -n yum install -y docker >"$log" 2>&1; then
                        tail -n 20 "$log" >&2
                        exit 1
                    fi
                else
                    printf 'SWARMHUB_DOCKER_MANUAL_INSTALL\n'
                    exit 0
                fi
            fi
            sudo -n systemctl enable --now docker
            sudo -n usermod -aG docker "$target"
            acl_applied=no
            if command -v setfacl >/dev/null 2>&1 && [ ! -L /var/run/docker.sock ] && [ -S /var/run/docker.sock ]; then
                if sudo -n setfacl -m "u:${target}:rw" /var/run/docker.sock 2>/dev/null; then acl_applied=yes; fi
            fi
            if [ "$acl_applied" = no ]; then printf 'SWARMHUB_DOCKER_NEEDS_RESTART\n'; fi
            """#
        default:
            return nil
        }
    }

    // MARK: iPhone / Tailscale Serve setup

    static let defaultLaunchdLabel = "com.konrad.agentapp.service"

    enum TailscaleStatus: Equatable, Sendable {
        case ready(dnsName: String)
        case notInstalled
        case needsLogin
        case notRunning
        case missingDNSName
        case failed(String)
    }

    static func isSafeTailscaleHost(_ host: String) -> Bool {
        guard !host.isEmpty, host.count <= 253, host.contains("."), !host.contains(".."),
              !host.hasPrefix("."), !host.hasSuffix("."), !host.hasPrefix("-"), !host.hasSuffix("-") else { return false }
        return host.unicodeScalars.allSatisfy {
            $0.isASCII && (CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "-")
        }
    }

    static func isSafeRemoteHost(_ host: String) -> Bool {
        let parts = host.split(separator: ":", maxSplits: 2, omittingEmptySubsequences: false)
        guard parts.count == 1 || parts.count == 2 else { return false }
        guard isSafeTailscaleHost(String(parts[0])) else { return false }
        if parts.count == 2 {
            guard let port = Int(parts[1]), (1...65535).contains(port), String(port) == String(parts[1]) else { return false }
        }
        return true
    }

    static func isSafeLaunchdLabel(_ label: String) -> Bool {
        guard (1...100).contains(label.count), !label.hasPrefix(".") else { return false }
        return label.unicodeScalars.allSatisfy {
            $0.isASCII && (CharacterSet.alphanumerics.contains($0) || "._-".unicodeScalars.contains($0))
        }
    }

    static func tailscaleStatusScript() -> String {
        #"""
        set -u
        ts=""
        for candidate in "$(command -v tailscale 2>/dev/null || true)" /opt/homebrew/bin/tailscale /usr/local/bin/tailscale /usr/bin/tailscale /Applications/Tailscale.app/Contents/MacOS/Tailscale; do
            if [ -n "$candidate" ] && [ -x "$candidate" ]; then
                ts="$candidate"
                break
            fi
        done
        if [ -z "$ts" ]; then
            printf 'SWARMHUB_TAILSCALE_NOT_INSTALLED\n'
            exit 0
        fi
        if out=$("$ts" status --peers=false --json 2>&1); then
            printf '%s\n' "$out"
            exit 0
        fi
        case "$out" in
            *"flag provided but not defined"*)
                out=$("$ts" status --json 2>&1) || true
                printf '%s\n' "$out"
                exit 0
                ;;
        esac
        printf '%s\n' "$out"
        exit 0
        """#
    }

    static func parseTailscaleStatus(_ output: String) -> TailscaleStatus {
        let lines = output.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        if lines.contains("SWARMHUB_TAILSCALE_NOT_INSTALLED") { return .notInstalled }

        struct RawStatus: Decodable {
            struct SelfNode: Decodable {
                let DNSName: String?
            }
            let BackendState: String?
            let selfNode: SelfNode?
            enum CodingKeys: String, CodingKey {
                case BackendState
                case selfNode = "Self"
            }
        }

        let trimmed = output.trimmingCharacters(in: .whitespacesAndNewlines)
        if let data = trimmed.data(using: .utf8), let parsed = try? JSONDecoder().decode(RawStatus.self, from: data) {
            let state = parsed.BackendState?.trimmingCharacters(in: .whitespacesAndNewlines)
            switch state {
            case "NeedsLogin", "NeedsMachineAuth", "NoState":
                return .needsLogin
            case "Stopped", "Starting":
                return .notRunning
            case "Running", nil:
                var dns = (parsed.selfNode?.DNSName ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
                while dns.hasSuffix(".") { dns.removeLast() }
                if dns.isEmpty { return .missingDNSName }
                guard isSafeTailscaleHost(dns) else {
                    return .failed("Tailscale returned an unexpected host name.")
                }
                return .ready(dnsName: dns)
            case let other?:
                return .failed("Tailscale state is \(other). Sign in and connect Tailscale, then try again.")
            }
        }

        let lower = trimmed.lowercased()
        if lower.contains("logged out") || lower.contains("needs login") || lower.contains("needslogin") {
            return .needsLogin
        }
        if lower.contains("failed to connect to local tailscaled") || lower.contains("is tailscaled running") || lower.contains("not running") {
            return .notRunning
        }
        let detail = lines.last(where: { !$0.isEmpty }) ?? "Tailscale did not return status."
        return .failed(detail)
    }

    static func tailscaleServeScript(port: Int, httpsPort: Int = PhonePairing.servePort) -> String? {
        guard (1...65535).contains(port), (1...65535).contains(httpsPort) else { return nil }
        return #"""
        set -u
        ts=""
        for candidate in "$(command -v tailscale 2>/dev/null || true)" /opt/homebrew/bin/tailscale /usr/local/bin/tailscale /usr/bin/tailscale /Applications/Tailscale.app/Contents/MacOS/Tailscale; do
            if [ -n "$candidate" ] && [ -x "$candidate" ]; then
                ts="$candidate"
                break
            fi
        done
        if [ -z "$ts" ]; then
            printf 'SWARMHUB_TAILSCALE_NOT_INSTALLED\n'
            exit 0
        fi
        target="http://127.0.0.1:\#(port)"
        if out=$("$ts" serve --bg --https=\#(httpsPort) "$target" 2>&1); then
            printf 'SWARMHUB_TAILSCALE_SERVE_OK\n'
            exit 0
        fi
        case "$out" in
            *"not enabled on your tailnet"*|*"login.tailscale.com/f/serve"*)
                printf 'SWARMHUB_TAILSCALE_SERVE_NOT_ENABLED\n'
                printf '%s\n' "$out"
                exit 0
                ;;
        esac
        if [ "$(uname -s)" = Linux ]; then
            case "$out" in
                *[Aa]"ccess denied"*|*[Pp]"ermission denied"*|*"serve config denied"*|*"must be root"*|*"operator"*)
                    if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
                        if out=$(sudo -n "$ts" serve --bg --https=\#(httpsPort) "$target" 2>&1); then
                            printf 'SWARMHUB_TAILSCALE_SERVE_OK\n'
                            exit 0
                        fi
                        case "$out" in
                            *"not enabled on your tailnet"*|*"login.tailscale.com/f/serve"*)
                                printf 'SWARMHUB_TAILSCALE_SERVE_NOT_ENABLED\n'
                                printf '%s\n' "$out"
                                exit 0
                                ;;
                        esac
                    else
                        printf 'SWARMHUB_TAILSCALE_SERVE_PERMISSION_DENIED\n'
                        printf '%s\n' "$out"
                        exit 0
                    fi
                    ;;
            esac
        fi
        printf 'SWARMHUB_TAILSCALE_SERVE_FAILED\n'
        printf '%s\n' "$out"
        exit 0
        """#
    }

    static func tailscaleServeProblem(in output: String, serverName: String) -> String? {
        let lines = output.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        if lines.contains("SWARMHUB_TAILSCALE_SERVE_OK") { return nil }
        if lines.contains("SWARMHUB_TAILSCALE_NOT_INSTALLED") {
            return "Tailscale is not installed on \(serverName). Install Tailscale and sign in, then try again."
        }
        if lines.contains("SWARMHUB_TAILSCALE_SERVE_NOT_ENABLED") {
            let link = lines.compactMap { line -> String? in
                guard let range = line.range(of: #"https://login\.tailscale\.com/[^\s]+"#, options: .regularExpression) else { return nil }
                return String(line[range])
            }.first
            if let link {
                return "Tailscale Serve is not enabled on your tailnet. Enable Serve at \(link), then try again."
            }
            return "Tailscale Serve is not enabled on your tailnet. Enable Serve in the Tailscale admin console, then try again."
        }
        if lines.contains("SWARMHUB_TAILSCALE_SERVE_PERMISSION_DENIED") {
            return "Tailscale Serve needs operator permission on \(serverName). Run sudo tailscale set --operator=$USER on the server, or follow the manual instructions below."
        }
        let detail = lines.filter { !$0.isEmpty && !$0.hasPrefix("SWARMHUB_TAILSCALE_") }.last
        if let detail {
            return "Couldn’t configure Tailscale Serve on \(serverName): \(detail)"
        }
        return "Couldn’t configure Tailscale Serve on \(serverName)."
    }

    static func persistRemoteHostScript(remoteHost: String, port: Int, launchdLabel: String = defaultLaunchdLabel) -> String? {
        guard isSafeRemoteHost(remoteHost), (1...65535).contains(port), isSafeLaunchdLabel(launchdLabel) else { return nil }
        return #"""
        set -eu
        umask 077
        host='\#(remoteHost)'
        port='\#(port)'
        label='\#(launchdLabel)'
        url="http://127.0.0.1:$port/"

        merge_hosts() {
            (
                set -f
                existing="$1"
                target="$2"
                target_lc=$(printf '%s' "$target" | tr 'A-Z' 'a-z')
                result=""
                found=no
                IFS=','
                for item in $existing; do
                    item=$(printf '%s' "$item" | tr -d ' \t\r\n')
                    [ -z "$item" ] && continue
                    item_lc=$(printf '%s' "$item" | tr 'A-Z' 'a-z')
                    if [ "$item_lc" = "$target_lc" ]; then
                        found=yes
                    fi
                    if [ -z "$result" ]; then
                        result="$item"
                    else
                        result="$result,$item"
                    fi
                done
                if [ "$found" = no ]; then
                    if [ -z "$result" ]; then
                        result="$target"
                    else
                        result="$result,$target"
                    fi
                fi
                printf '%s' "$result"
            )
        }

        wait_ready() {
            deadline=$(( $(date +%s) + \#(HerdrLocalService.startLimitSeconds) ))
            while [ "$(date +%s)" -lt "$deadline" ]; do
                if curl -fsS --max-time 1 "$url" >/dev/null 2>&1; then
                    printf 'SWARMHUB_REMOTE_HOST_PERSISTED\n'
                    exit 0
                fi
                sleep 1
            done
            printf 'SWARMHUB_SERVICE_RESTART_TIMEOUT\n'
            exit 0
        }

        os=$(uname -s)
        if [ "$os" = Linux ]; then
            unit_name=swarmhub-herdr.service
            unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$unit_name"
            if ! command -v systemctl >/dev/null 2>&1 || ! systemctl --user show-environment >/dev/null 2>&1 || [ ! -f "$unit" ]; then
                printf 'SWARMHUB_SERVICE_MANUAL_RESTART\n'
                exit 0
            fi
            dropin_dir="$unit.d"
            dropin="$dropin_dir/20-swarmhub-remote-hosts.conf"
            existing=""
            if [ -f "$dropin" ]; then
                existing=$(sed -n 's/^Environment=["]*SWARMHUB_REMOTE_HOSTS=//p' "$dropin" | tail -n 1 | tr -d '"')
            fi
            if [ -z "$existing" ]; then
                env_line=$(systemctl --user show "$unit_name" -p Environment --value 2>/dev/null || true)
                set -f
                for token in $env_line; do
                    case "$token" in
                        SWARMHUB_REMOTE_HOSTS=*)
                            existing="${token#SWARMHUB_REMOTE_HOSTS=}"
                            ;;
                    esac
                done
                set +f
            fi
            merged=$(merge_hosts "$existing" "$host")
            mkdir -p "$dropin_dir"
            printf '[Service]\nEnvironment=SWARMHUB_REMOTE_HOSTS=%s\n' "$merged" > "$dropin"
            systemctl --user daemon-reload
            systemctl --user restart "$unit_name"
            wait_ready
        elif [ "$os" = Darwin ]; then
            plist="$HOME/Library/LaunchAgents/$label.plist"
            if [ ! -f "$plist" ] || [ ! -x /usr/libexec/PlistBuddy ]; then
                printf 'SWARMHUB_SERVICE_MANUAL_RESTART\n'
                exit 0
            fi
            /usr/libexec/PlistBuddy -c "Add :EnvironmentVariables dict" "$plist" >/dev/null 2>&1 || true
            existing=$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:SWARMHUB_REMOTE_HOSTS" "$plist" 2>/dev/null || true)
            merged=$(merge_hosts "$existing" "$host")
            /usr/libexec/PlistBuddy -c "Set :EnvironmentVariables:SWARMHUB_REMOTE_HOSTS $merged" "$plist" >/dev/null 2>&1 \
                || /usr/libexec/PlistBuddy -c "Add :EnvironmentVariables:SWARMHUB_REMOTE_HOSTS string $merged" "$plist"
            uid=$(id -u)
            launchctl bootout "gui/$uid/$label" >/dev/null 2>&1 || true
            i=0
            while launchctl print "gui/$uid/$label" >/dev/null 2>&1 && [ "$i" -lt 40 ]; do
                sleep 0.25
                i=$((i + 1))
            done
            loaded=no
            boot_err=""
            for _ in 1 2 3 4 5; do
                if boot_err=$(launchctl bootstrap "gui/$uid" "$plist" 2>&1); then
                    loaded=yes
                    break
                fi
                sleep 1
            done
            if [ "$loaded" = no ]; then
                case "$boot_err" in
                    *"Could not find domain"*|*"not supported"*)
                        printf 'SWARMHUB_SERVICE_NO_SESSION\n'
                        exit 0
                        ;;
                esac
                printf '%s\n' "$boot_err" >&2
                exit 1
            fi
            wait_ready
        else
            printf 'SWARMHUB_SERVICE_MANUAL_RESTART\n'
            exit 0
        fi
        """#
    }

    static func persistRemoteHostProblem(in output: String, remoteHost: String, serverName: String) -> String? {
        let lines = output.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        if lines.contains("SWARMHUB_REMOTE_HOST_PERSISTED") { return nil }
        if lines.contains("SWARMHUB_SERVICE_NO_SESSION") {
            return "Updated the service configuration on \(serverName), but macOS requires a logged-in desktop session to reload it. Restart the service at the Mac, then try again."
        }
        if lines.contains("SWARMHUB_SERVICE_RESTART_TIMEOUT") {
            return "Updated SWARMHUB_REMOTE_HOSTS on \(serverName), but the workspace service did not answer in time after restarting. Wait a moment and click Retry."
        }
        if lines.contains("SWARMHUB_SERVICE_MANUAL_RESTART") {
            return "Tailscale Serve is configured for \(remoteHost), but SwarmHub could not find a managed workspace service to restart on \(serverName). Add SWARMHUB_REMOTE_HOSTS=\(remoteHost) to the workspace service and restart it."
        }
        return "Couldn’t update SWARMHUB_REMOTE_HOSTS on \(serverName). Follow the manual instructions below."
    }

    private final class ShellHandle: @unchecked Sendable {
        let process = Process()
        let out = Pipe()
        let err = Pipe()
    }

    static func runLocalShell(_ script: String, timeout: Duration = .seconds(60)) async throws -> String {
        let seconds = max(1.0, Double(timeout.components.seconds) + Double(timeout.components.attoseconds) / 1e18)
        return try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let handle = ShellHandle()
                handle.process.executableURL = URL(fileURLWithPath: "/bin/sh")
                handle.process.arguments = ["-c", script]
                handle.process.standardInput = FileHandle.nullDevice
                handle.process.standardOutput = handle.out
                handle.process.standardError = handle.err
                do {
                    try handle.process.run()
                } catch {
                    continuation.resume(throwing: BackendError.unavailable(error.localizedDescription))
                    return
                }
                let pid = handle.process.processIdentifier
                let timedOut = LockedValue(false)
                let timer = DispatchWorkItem {
                    if handle.process.isRunning {
                        _ = timedOut.swap(true)
                        kill(pid, SIGKILL)
                    }
                }
                DispatchQueue.global().asyncAfter(deadline: .now() + seconds, execute: timer)
                let stderrBox = LockedValue(Data())
                let group = DispatchGroup()
                group.enter()
                DispatchQueue.global(qos: .utility).async {
                    let data = handle.err.fileHandleForReading.readDataToEndOfFile()
                    _ = stderrBox.swap(data)
                    group.leave()
                }
                let stdoutData = handle.out.fileHandleForReading.readDataToEndOfFile()
                group.wait()
                handle.process.waitUntilExit()
                timer.cancel()
                if timedOut.current {
                    continuation.resume(throwing: BackendError.unavailable("The setup command timed out."))
                    return
                }
                let text = String(decoding: stdoutData, as: UTF8.self)
                let problem = String(decoding: stderrBox.current, as: UTF8.self)
                if handle.process.terminationStatus == 0 {
                    continuation.resume(returning: text.trimmingCharacters(in: .whitespacesAndNewlines))
                } else {
                    let line = problem.split(whereSeparator: \.isNewline)
                        .map { $0.trimmingCharacters(in: .whitespaces) }
                        .last(where: { !$0.isEmpty }) ?? "Setup command exited with status \(handle.process.terminationStatus)."
                    continuation.resume(throwing: BackendError.unavailable(line))
                }
            }
        }
    }
}
