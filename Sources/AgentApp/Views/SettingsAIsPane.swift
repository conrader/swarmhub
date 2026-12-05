import SwiftUI

/// The active Mac workspace's executable inventory and registration.
struct SettingsAIsPane: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    let server: HerdrServer
    @State private var report: HerdrLocalReport?
    @State private var offeredTemplates: Set<String>?
    @State private var scanning = false
    @State private var problem: String?
    @State private var receipt: String?

    private var changing: Bool { store.serversChangingAIs.contains(server.id) }
    private var busy: Bool { scanning || changing }
    private var needsSetup: Bool {
        guard !store.herdrConfigured else { return false }
        if let report { return !report.service.installed && !report.service.answers }
        return !store.localService.isPlaced
    }

    var body: some View {
        SettingBlock(title: "AIs on \(server.name)") {
            VStack(alignment: .leading, spacing: 12) {
                if needsSetup {
                    StatusCard(kind: .info, title: "Set up a server to manage its AIs.")
                    Button("Set Up Server…") { store.openSetup(openWindow: openWindow) }
                } else {
                    if busy {
                        StatusCard(kind: .working, title: changing ? "Adding AI…" : "Scanning for AIs…")
                    }
                    if let problem {
                        StatusCard(kind: .warning, title: "Couldn’t check AIs on \(server.name).", detail: problem)
                    }
                    if let receipt { StatusCard(kind: .good, title: receipt) }
                    HStack {
                        Button(problem == nil ? "Scan again" : "Retry") { Task { await refresh() } }.disabled(busy)
                        if let report, report.canAddAi != true {
                            SettingsPaneButton(title: "Software Update…", pane: .updates)
                        }
                    }
                    if let report {
                        if report.canAddAi != true {
                            Text("Update this Mac’s workspace server to add newly installed AIs here.")
                                .font(.callout).foregroundStyle(.secondary)
                        }
                        if report.programs.isEmpty {
                            Text("This workspace reported no AI programs.").foregroundStyle(.secondary)
                        }
                        ForEach(report.programs) { program in
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text(program.name).font(.headline)
                                    Spacer()
                                    if program.installed && program.templateWritten == true {
                                        if offeredTemplates?.contains(program.template) == true {
                                            Label("Added", systemImage: "checkmark.circle").foregroundStyle(.secondary)
                                        } else {
                                            Text(offeredTemplates == nil ? "Registered on this Mac" : "Unavailable on server")
                                                .foregroundStyle(.secondary)
                                        }
                                    } else if program.installed {
                                        if report.canAddAi == true {
                                            Button("Add AI") { Task { await refresh(adding: program) } }
                                                .buttonStyle(.appleProminent).disabled(busy)
                                                .accessibilityLabel("Add " + program.name)
                                        } else {
                                            Text("Installed").foregroundStyle(.secondary)
                                        }
                                    } else {
                                        Text("Not detected").foregroundStyle(.secondary)
                                    }
                                }
                                if !program.installed {
                                    Text(program.how).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                                } else if let note = program.firstTime, program.id == "antigravity" {
                                    Text(note).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                                }
                            }.appleCard(padding: 12)
                        }
                    }
                }
            }
        }
        // If this pane reopens during a registration, check the inventory when that registration finishes.
        .task(id: changing) {
            if store.launchWorkEnabled, !changing, report == nil, problem == nil { await refresh() }
        }
    }

    private func refresh(adding program: HerdrLocalReport.Program? = nil) async {
        guard !busy, isCurrent, !needsSetup else { return }
        if program != nil { store.serversChangingAIs.insert(server.id) } else { scanning = true }
        defer {
            if program != nil { store.serversChangingAIs.remove(server.id) } else { scanning = false }
        }
        let service = store.localService
        problem = nil
        receipt = nil
        offeredTemplates = nil
        let inventory: HerdrLocalReport
        do {
            if let program {
                inventory = try await service.addAI(program.id, port: server.port)
            } else {
                inventory = try await service.status(port: server.port)
            }
            guard isCurrent else { return }
            report = inventory
            guard !needsSetup else { return }
        } catch {
            guard isCurrent else { return }
            report = nil
            problem = error.localizedDescription
            return
        }

        do {
            if let program, inventory.program(template: program.template)?.templateWritten != true {
                throw HerdrLocalFailure(kind: "template", message: "The workspace could not register " + program.name + ".")
            }
            let available = try await store.herdrTemplates(on: server)
            guard isCurrent else { return }
            let names = Set(available.map(\.name))
            offeredTemplates = names
            store.serverAIRevision += 1
            if let program {
                guard names.contains(program.template) else {
                    throw HerdrLocalFailure(kind: "template", message: "The local server could not load the template for " + program.name + ".")
                }
                receipt = program.name + " added. Choose it in your bot’s Model tab."
            }
        } catch {
            guard isCurrent else { return }
            problem = error.localizedDescription
        }
    }

    private var isCurrent: Bool { !Task.isCancelled && store.theHerdrServer == server }
}
