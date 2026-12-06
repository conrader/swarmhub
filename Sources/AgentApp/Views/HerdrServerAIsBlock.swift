import SwiftUI

extension HerdrClient {
    struct ServerAIs: Decodable, Sendable, Equatable {
        struct Program: Decodable, Sendable, Equatable, Identifiable {
            let id: String
            let name: String
            let installed: Bool
            var template: String? = nil
            var templateWritten: Bool? = nil
            var canInstall: Bool? = nil
            var preparationNeeded: Bool? = nil
            let how: String
            var firstTime: String? = nil

            var authoritativePreparationNeeded: Bool? {
                // Older servers reported false when the executable could not be found.
                if !installed && preparationNeeded == false { return nil }
                return preparationNeeded
            }

            var needsPreparationRetry: Bool {
                installed && templateWritten == true && preparationNeeded == true
            }

            var templateName: String? {
                if let template { return template }
                switch id {
                case "claude", "codex", "opencode", "antigravity": return "swarmhub-" + id
                default: return nil
                }
            }

            func manualInstallInstructions(verifiedInventory: Bool) -> String {
                if verifiedInventory, !how.isEmpty { return how }
                switch id {
                case "claude": return "Use Claude Code’s official installer at claude.ai/install.sh."
                case "codex": return "Follow the Codex CLI installation instructions at developers.openai.com/codex."
                case "opencode": return "Install OpenCode V2.3 or later from opencode.ai."
                case "antigravity": return "Install Antigravity CLI (agy) from antigravity.google."
                default: return how
                }
            }

            var signInInstructions: String {
                switch id {
                case "opencode":
                    return "Configure and test your provider in OpenCode V2.3 or later on the workspace host."
                case "claude", "codex", "antigravity":
                    let command = id == "claude" ? "claude auth login" : id == "codex" ? "codex login --device-auth" : "agy"
                    return "If sign-in is needed, select this AI in your bot’s Model tab and use Sign In in Overview, or run \(command) as the workspace user on the host."
                default:
                    return "Complete provider setup and any first-run prompts on the workspace host."
                }
            }
        }

        let programs: [Program]
        var canAddAi: Bool? = nil
        var verifiedInstall: Bool? = nil
        var preparation: [HerdrLocalReport.FirstTime]? = nil
    }

    func serverAIs() async throws -> ServerAIs { try await get("/api/ais") }

    func addServerAI(_ id: String) async throws -> ServerAIs {
        try await post(aiPath(id), [:], timeout: 90)
    }

    func installServerAI(_ id: String) async throws -> ServerAIs {
        try await post(aiPath(id) + "/install", [:], timeout: 850)
    }

    private func aiPath(_ id: String) throws -> String {
        guard id.range(of: #"\A[a-z0-9][a-z0-9_-]{0,31}\z"#, options: .regularExpression) != nil
        else { throw Failure.invalidURL }
        return "/api/ais/" + id
    }
}

extension HerdrClient.Failure {
    var isMissingAIMutationRoute: Bool {
        guard case .http(let code, _) = self else { return false }
        return code == 404 || code == 405
    }
}

@MainActor
struct HerdrServerAIsBlock: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    let server: HerdrServer
    var openConnection: (() -> Void)? = nil
    @State private var inventory: HerdrClient.ServerAIs?
    @State private var templates: [String: HerdrClient.Template] = [:]
    @State private var checkedTemplates = false
    @State private var problem: String?
    @State private var receipt: String?
    @State private var codexPreparation = HerdrCodexPreparation()
    @State private var workspaceRoot: String?
    @State private var preparation: [HerdrLocalReport.FirstTime] = []
    @State private var preparationID: String?
    @State private var inventoryCurrent = false
    @State private var olderServer = false
    @State private var missingAddRoute = false
    @State private var missingInstallRoute = false
    @State private var scanning = false
    @State private var visit = UUID()

    private var changing: Bool { store.serversChangingAIs.contains(server.id) }
    private var busy: Bool { scanning || changing }
    private var canAdd: Bool { inventory?.canAddAi == true && !missingAddRoute }
    private var needsUpdate: Bool {
        olderServer || missingAddRoute || missingInstallRoute || (inventory.map {
            $0.canAddAi != true || ($0.verifiedInstall != true && $0.programs.contains { !$0.installed })
        } ?? false)
    }
    private var host: String { server.kind == .local ? "this Mac (\(server.name))" : server.name }

    var body: some View {
        SettingBlock(title: "AIs on \(server.name)") {
            VStack(alignment: .leading, spacing: 12) {
                if busy {
                    StatusCard(kind: .working, title: changing ? "Preparing AI on \(server.name)…" : "Scanning \(server.name) for AIs…")
                }
                if let problem {
                    StatusCard(kind: .warning, title: "AI setup on \(server.name) needs attention.", detail: problem)
                }
                if let receipt { StatusCard(kind: .good, title: receipt) }
                if olderServer {
                    StatusCard(kind: .info, title: "Update the workspace on \(server.name) to manage its AIs, then scan again.")
                } else if inventory != nil, !canAdd {
                    Text("Update the workspace on \(server.name) to register installed AIs here, then scan again.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if needsUpdate {
                    Text("Update the workspace on \(server.name) to check which AIs it can install.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                    Button(problem != nil || needsUpdate ? "Retry scan" : "Scan again") { scan() }.disabled(busy)
                    if needsUpdate { SettingsPaneButton(title: "Software Update…", pane: .updates) }
                    if problem != nil, let openConnection { Button("Connection Settings", action: openConnection) }
                    if server.kind == .local, !store.herdrConfigured, inventory == nil {
                        Button("Set Up Server…") { store.openSetup(openWindow: openWindow) }
                    }
                }
                if let inventory {
                    let programs = inventory.programs.filter {
                        $0.id != "gemini" && !HerdrRetiredProgram.isRetired(name: $0.template ?? "")
                    }
                    if programs.isEmpty {
                        Text("This workspace reported no supported AI programs.").foregroundStyle(.secondary)
                    }
                    ForEach(programs) { program in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text(program.name).font(.headline)
                                Spacer()
                                action(for: program).disabled(!inventoryCurrent)
                            }
                            if !program.installed && !canInstall(program) {
                                manualInstallation(for: program)
                            } else if let template = availableTemplate(for: program), let error = template.error {
                                Text(error).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                                Button("Check template again") { scan() }.disabled(busy)
                            } else if program.templateWritten == true, checkedTemplates, availableTemplate(for: program) == nil {
                                Text("The workspace wrote the template, but Herdr hasn’t loaded it. Check the Core connection and scan again.")
                                    .font(.callout).foregroundStyle(.secondary)
                            }
                            let steps = preparationSteps(for: program)
                            AIPreparationDetails(steps: steps)
                            if program.installed {
                                if let note = program.firstTime,
                                   !steps.contains(where: \.done) {
                                    Text(note).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                                }
                                Text(program.signInInstructions).font(.callout).foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        }.appleCard(padding: 12)
                    }
                }
            }
        }
        .onDisappear { visit = UUID() }
        .task(id: changing) {
            if store.launchWorkEnabled, !changing, !inventoryCurrent, problem == nil, !olderServer {
                await refresh(ticket: visit)
            }
        }
    }

    @ViewBuilder private func action(for program: HerdrClient.ServerAIs.Program) -> some View {
        if program.installed {
            if isAvailable(program) {
                Label("Added", systemImage: "checkmark.circle").foregroundStyle(.secondary)
            } else if canAdd, program.templateWritten != true {
                Button("Add \(program.name)") { change(program, install: false) }.disabled(busy)
            } else {
                Text(program.templateWritten == true ? "Template written" : "Installed").foregroundStyle(.secondary)
            }
            if canAdd, program.templateWritten == true, program.needsPreparationRetry || codexPreparationIncomplete(for: program) {
                Button("Retry preparation") { change(program, install: false) }.disabled(busy)
            }
        } else if canInstall(program) {
            Button("Install \(program.name)") { change(program, install: true) }.disabled(busy)
        } else {
            Text("Not installed").foregroundStyle(.secondary)
        }
    }

    private func canInstall(_ program: HerdrClient.ServerAIs.Program) -> Bool {
        !missingInstallRoute && inventory?.verifiedInstall == true && program.canInstall == true
    }

    private func manualInstallation(for program: HerdrClient.ServerAIs.Program) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(installationGuide(for: program))
                .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
            Button("Check installation") { scan() }.disabled(busy)
        }
    }

    private func installationGuide(for program: HerdrClient.ServerAIs.Program) -> String {
        let instructions = program.manualInstallInstructions(verifiedInventory: inventory?.verifiedInstall == true)
        let next = canAdd ? "Then choose Check installation and Add \(program.name)." : "Then choose Check installation. Update the workspace if registration is unavailable."
        return "Use a terminal on \(host) as the account running the workspace. \(instructions) Make the executable available on that account’s workspace PATH. \(next)"
    }

    private func availableTemplate(for program: HerdrClient.ServerAIs.Program) -> HerdrClient.Template? {
        program.templateName.flatMap { templates[$0] }
    }

    private func codexPreparationIncomplete(for program: HerdrClient.ServerAIs.Program) -> Bool {
        program.id == "codex" && codexPreparation.needed == true
    }

    private func preparationSteps(for program: HerdrClient.ServerAIs.Program) -> [HerdrLocalReport.FirstTime] {
        if program.id == "codex" { return codexPreparation.steps }
        return preparationID == program.id ? preparation : []
    }

    private func isAvailable(_ program: HerdrClient.ServerAIs.Program) -> Bool {
        guard program.installed, program.templateWritten != false,
              !codexPreparationIncomplete(for: program), let template = availableTemplate(for: program) else { return false }
        return template.error == nil
    }

    private func scan() {
        let ticket = visit
        Task { await refresh(ticket: ticket) }
    }

    private func change(_ program: HerdrClient.ServerAIs.Program, install: Bool) {
        let ticket = visit
        Task { await refresh(ticket: ticket, program: program, install: install) }
    }

    private func isCurrent(_ ticket: UUID) -> Bool {
        !Task.isCancelled && visit == ticket && store.theHerdrServer == server
    }

    private func refresh(ticket: UUID, program: HerdrClient.ServerAIs.Program? = nil, install: Bool = false) async {
        guard !busy, isCurrent(ticket) else { return }
        if program != nil { store.serversChangingAIs.insert(server.id) } else { scanning = true }
        defer {
            if program != nil { store.serversChangingAIs.remove(server.id) } else { scanning = false }
        }
        problem = nil
        receipt = nil
        if program != nil { preparation = []; preparationID = nil }
        inventoryCurrent = false
        if program == nil {
            missingAddRoute = false
            missingInstallRoute = false
        }
        do {
            var codexMutation = false
            var client = try store.herdrClient(for: server)
            client.beforeMutation = {
                guard isCurrent(ticket) else { throw CancellationError() }
            }
            if let program {
                do {
                    let answer = if install {
                        try await client.installServerAI(program.id)
                    } else {
                        try await client.addServerAI(program.id)
                    }
                    guard isCurrent(ticket) else { return }
                    codexMutation = program.id == "codex"
                    takeInventory(answer, codexMutation: codexMutation)
                    if !codexMutation {
                        preparation = answer.preparation ?? []
                        preparationID = program.id
                    }
                } catch {
                    guard isCurrent(ticket) else { return }
                    if (error as? HerdrClient.Failure)?.isMissingAIMutationRoute == true {
                        if install { missingInstallRoute = true } else { missingAddRoute = true }
                        problem = install ? "Installation is unavailable on this workspace version. Update the workspace and retry." : "Registration is unavailable on this workspace version. Update the workspace and retry."
                    } else {
                        problem = error.localizedDescription
                    }
                    if let updated = try? await client.serverAIs(), isCurrent(ticket) {
                        takeInventory(updated)
                    }
                }
            } else {
                let answer = try await client.serverAIs()
                guard isCurrent(ticket) else { return }
                takeInventory(answer)
            }
            guard isCurrent(ticket) else { return }
            if inventory?.programs.contains(where: { $0.installed && $0.templateName != nil }) == true {
                let workspace = try await client.workspace()
                guard isCurrent(ticket) else { return }
                if let root = workspace.workspaceRoot {
                    if let workspaceRoot, root != workspaceRoot, let inventory {
                        codexPreparation = HerdrCodexPreparation()
                        codexPreparation.record(inventory, codexMutation: codexMutation)
                    }
                    workspaceRoot = root
                }
                templates = workspace.templates.reduce(into: [:]) { $0[$1.name] = $1 }
                checkedTemplates = true
            }
            store.serverAIRevision += 1
            if let program, problem == nil {
                if codexPreparationIncomplete(for: program) {
                    problem = "Codex preparation is incomplete."
                } else if let updated = inventory?.programs.first(where: { $0.id == program.id }), updated.installed, isAvailable(updated) {
                    receipt = "\(program.name) is available to bots."
                } else {
                    problem = "\(program.name) is not available to bots yet. Check its installation and template below, then retry."
                }
            }
        } catch {
            guard isCurrent(ticket) else { return }
            if !inventoryCurrent, program == nil, case .http(404, _)? = error as? HerdrClient.Failure {
                olderServer = true
                inventory = nil
                templates = [:]
            } else {
                inventoryCurrent = false
                let detail = error.localizedDescription
                problem = problem.map { $0 + "\n" + detail } ?? detail
            }
        }
    }

    private func takeInventory(_ answer: HerdrClient.ServerAIs, codexMutation: Bool = false) {
        codexPreparation.record(answer, codexMutation: codexMutation)
        inventory = answer
        inventoryCurrent = true
        olderServer = false
        checkedTemplates = false
        templates = [:]
    }
}

struct AIPreparationDetails: View {
    let steps: [HerdrLocalReport.FirstTime]

    var body: some View {
        ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
            if let what = step.what {
                Label(what, systemImage: "checkmark.circle")
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if !step.done, let why = step.why {
                Label(why, systemImage: "exclamationmark.triangle")
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}
