import SwiftUI

extension HerdrClient {
    /// `GET /api/ais`: the AI programs on the server (`service.rs`), as `service status` lists them.
    struct ServerAIs: Decodable, Sendable, Equatable {
        struct Program: Decodable, Sendable, Equatable, Identifiable {
            let id: String
            let name: String
            let installed: Bool
            /// The template bots start it from (`swarmhub-claude`); an older server leaves it out.
            var template: String? = nil
            /// The server has a template for it, so a bot can run on it.
            var templateWritten: Bool? = nil
            /// The server has the installer and its prerequisites.
            var canInstall: Bool? = nil
            let how: String
        }
        let programs: [Program]
        var canAddAi: Bool? = nil
    }

    func serverAIs() async throws -> ServerAIs { try await get("/api/ais") }

    func addServerAI(_ id: String) async throws -> ServerAIs { try await post("/api/ais/\(id)", [:]) }

    /// npm can take minutes on a small server.
    func installServerAI(_ id: String) async throws -> ServerAIs { try await post("/api/ais/\(id)/install", [:], timeout: 660) }
}

/// AI inventory and actions served by the active workspace, including a locally launched workspace without a CLI.
struct HerdrServerAIsBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    var openConnection: (() -> Void)? = nil
    @State private var inventory: HerdrClient.ServerAIs?
    @State private var problem: String?
    @State private var receipt: String?
    @State private var olderServer = false
    @State private var scanning = false

    private var changing: Bool { store.serversChangingAIs.contains(server.id) }
    private var busy: Bool { scanning || changing }
    private var needsUpdate: Bool { olderServer || (inventory.map { $0.canAddAi != true } ?? false) }

    var body: some View {
        SettingBlock(title: "AIs on \(server.name)") {
            VStack(alignment: .leading, spacing: 12) {
                if busy {
                    StatusCard(kind: .working, title: changing ? "Updating AIs on \(server.name)…" : "Scanning \(server.name) for AIs…")
                }
                if let problem {
                    StatusCard(kind: .warning, title: "Couldn’t manage AIs on \(server.name).", detail: problem)
                }
                if let receipt { StatusCard(kind: .good, title: receipt) }
                if olderServer {
                    StatusCard(kind: .info, title: "Update \(server.name) to manage its AIs here.")
                } else if let inventory, inventory.canAddAi != true {
                    Text("Update this workspace server to add installed AIs here.").font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                    Button(problem != nil || olderServer ? "Retry" : "Scan again") { Task { await refresh() } }.disabled(busy)
                    if needsUpdate {
                        SettingsPaneButton(title: "Software Update…", pane: .updates)
                    } else if problem != nil, let openConnection {
                        Button("Connection Settings", action: openConnection)
                    }
                }
                if let inventory {
                    if inventory.programs.isEmpty {
                        Text("This workspace reported no AI programs.").foregroundStyle(.secondary)
                    }
                    ForEach(inventory.programs) { program in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text(program.name).font(.headline)
                                Spacer()
                                if program.installed && program.templateWritten == true {
                                    Label("Added", systemImage: "checkmark.circle").foregroundStyle(.secondary)
                                } else if program.installed {
                                    if inventory.canAddAi == true {
                                        Button("Add") { Task { await refresh(changing: program) } }
                                            .disabled(busy).accessibilityLabel("Add " + program.name)
                                    } else {
                                        Text("Installed").foregroundStyle(.secondary)
                                    }
                                } else if program.canInstall == true {
                                    Button("Install") { Task { await refresh(changing: program, install: true) } }
                                        .disabled(busy).accessibilityLabel("Install " + program.name)
                                } else {
                                    Text("Not installed").foregroundStyle(.secondary)
                                }
                            }
                            if !program.installed, program.canInstall != true {
                                Text(program.how).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                            }
                        }.appleCard(padding: 12)
                    }
                }
            }
        }
        // A reopened pane checks again once a registration or installation on this server finishes.
        .task(id: changing) {
            if store.launchWorkEnabled, !changing, inventory == nil, problem == nil, !olderServer { await refresh() }
        }
    }

    private func refresh(changing program: HerdrClient.ServerAIs.Program? = nil, install: Bool = false) async {
        guard !busy, isCurrent else { return }
        if program != nil { store.serversChangingAIs.insert(server.id) } else { scanning = true }
        defer {
            if program != nil { store.serversChangingAIs.remove(server.id) } else { scanning = false }
        }
        problem = nil
        receipt = nil
        olderServer = false
        do {
            let client = try store.herdrClient(for: server)
            let answer: HerdrClient.ServerAIs
            if let program {
                if install { answer = try await client.installServerAI(program.id) }
                else { answer = try await client.addServerAI(program.id) }
            } else {
                answer = try await client.serverAIs()
            }
            guard isCurrent else { return }
            inventory = answer
            if let program {
                store.serverAIRevision += 1
                receipt = program.name + (install ? " was installed and added. Sign in to it from a bot’s Overview." : " was added.")
            }
        } catch {
            guard isCurrent else { return }
            inventory = nil
            if program == nil, case .http(404, _)? = error as? HerdrClient.Failure {
                olderServer = true
            } else {
                problem = error.localizedDescription
            }
        }
    }

    private var isCurrent: Bool { !Task.isCancelled && store.theHerdrServer == server }
}
