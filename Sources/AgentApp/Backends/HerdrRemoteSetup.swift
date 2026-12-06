import Foundation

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

        progress(WizardCopy.startingRemote)
        if mac {
            _ = try await HerdrTunnel.run(#"""
                "$HOME/.local/bin/swarmhub-herdr" service install --port \#(server.port)
                """#, on: server, password: password, timeout: .seconds(180))
            return nil
        }
        let output = try await HerdrTunnel.run(HerdrRemoteSetup.linuxMoveSetup(port: server.port), on: server,
                                               password: password, timeout: .seconds(180))
        return HerdrRemoteSetup.lingerWarning(in: output, for: server)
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
            state_root="${XDG_STATE_HOME-$HOME/.local/state}"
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
        for attempt in $(seq 1 30); do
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
}
