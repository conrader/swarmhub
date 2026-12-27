import Foundation

/// One AI the server knows, as the wizard's "Your AIs" step shows it: not on the server yet (Install, when the
/// server can install it), on the server but not added for bots (Add), signed out (Sign in), signed in, or added
/// with no way for the server to tell (OpenCode, or an older server).
struct HerdrAIRow: Equatable, Identifiable, Sendable {
    enum State: Equatable, Sendable {
        case checking
        /// `how`: the server's sentence on getting it, shown when it cannot install it itself.
        case notInstalled(canInstall: Bool, how: String)
        case notAdded
        case signedOut(canSignIn: Bool)
        case signedIn
        /// Added for bots; whether it is signed in cannot be told. `canSignIn`: a sign-in can still be started.
        case unknown(canSignIn: Bool)
        /// Added for bots, but no model provider is connected in it (OpenCode): a bot cannot answer on it yet.
        case needsProvider
        /// Installing, adding or reading again: the row's button waits.
        case working
        case failed(String)
    }
    /// The server's id for the program (`/api/ais`); the template where the server lists no such program.
    let id: String
    let name: String
    /// The template bots start it from, once it is added.
    var template: String?
    var state: State
    /// An absent inventory field preserves any preparation status already reported for this server.
    var preparationNeeded: Bool? = nil
    var preparationUnverified = false
    var preparation: [HerdrLocalReport.FirstTime] = []
    var needsPreparationRetry: Bool { preparationNeeded == true }
    var isCodex: Bool { id == "codex" || template == "swarmhub-codex" }

    var canAdd = false
    var needsWorkspaceUpdate = false
    var installedVersion: String? = nil
    var latestVersion: String? = nil
    var updateAvailable = false
    var canUpdate = false
    var updateStatus: UpdateStatus? = nil
    /// How far the server's download is, while it installs this AI.
    var installProgress: HerdrClient.AIInstallProgress? = nil

    enum UpdateStatus: Equatable, Sendable {
        case updating
        case updated(String)
        case failed(String)
    }

    var isUpdating: Bool { updateStatus == .updating }
    var canStartUpdate: Bool { canUpdate && !isUpdating && state != .working && state != .checking }

    mutating func beginUpdate() {
        updateStatus = .updating
    }

    mutating func applyUpdateResult(_ answer: HerdrClient.ServerAIs) {
        if let updatedProgram = answer.programs.first(where: { $0.id == id }) {
            installedVersion = updatedProgram.installedVersion ?? answer.update?.installedVersion ?? installedVersion
            latestVersion = updatedProgram.latestVersion ?? latestVersion
            updateAvailable = updatedProgram.updateAvailable ?? false
            canUpdate = (answer.canUpdateAi ?? true) && (updatedProgram.canUpdate ?? canUpdate)
        } else if let version = answer.update?.installedVersion {
            installedVersion = version
            updateAvailable = false
        }
        updateStatus = .updated(answer.update?.message ?? WizardCopy.aiUpdated(name))
    }

    mutating func failUpdate(_ message: String) {
        updateStatus = .failed(message)
    }

    mutating func recordPreparation(_ answer: HerdrClient.ServerAIs) {
        guard isCodex else { return }
        var result = HerdrCodexPreparation(needed: preparationNeeded, steps: preparation)
        result.record(answer, codexMutation: true)
        preparationNeeded = result.needed
        preparation = result.steps
    }

    enum Mutation: Hashable {
        case add, install, update
    }

    func blocking(_ mutations: Set<Mutation>) -> Self {
        var row = self
        if mutations.contains(.add) {
            if state == .notAdded || needsPreparationRetry { row.needsWorkspaceUpdate = true }
            row.canAdd = false
        }
        if mutations.contains(.install), case .notInstalled(_, let how) = state {
            row.state = .notInstalled(canInstall: false, how: how)
            row.needsWorkspaceUpdate = true
        }
        if mutations.contains(.update) {
            row.canUpdate = false
        }
        return row
    }

    /// A bot can run on it now: signed in, or added where nothing tells otherwise.
    var usable: Bool {
        guard !needsPreparationRetry, !preparationUnverified else { return false }
        return switch state {
        case .signedIn, .unknown: template != nil
        default: false
        }
    }

    var canSignIn: Bool {
        switch state {
        case .signedOut(let can), .unknown(let can): can && template != nil
        default: false
        }
    }

    /// The rows for a server: one per program it lists (`/api/ais`, nil from a server that predates it), then one
    /// per template it offers that none of those programs is. `accounts`: the account reading of each template.
    static func rows(programs: [HerdrClient.ServerAIs.Program]?, offer: HerdrOffer?, accounts: [String: HerdrClient.RuntimeAccount?], failed: Set<String> = [], verifiedInstall: Bool = false, canAdd: Bool = false, canUpdateAi: Bool = false, missingInventoryRoute: Bool = false, inventoryReadFailed: Bool = false) -> [HerdrAIRow] {
        func state(template: String) -> State {
            if failed.contains(template) {
                return .failed("Sign-in not verified. Check the connection and try again.")
            }
            guard let account = accounts[template] ?? nil else { return .unknown(canSignIn: false) }
            switch account.state {
            case .signedIn: return .signedIn
            case .signedOut: return .signedOut(canSignIn: account.signIn == true)
            case .unreported where account.needsProvider == true: return .needsProvider
            case .unreported: return .unknown(canSignIn: account.signIn == true)
            }
        }
        var rows: [HerdrAIRow] = []
        var listed = Set<String>()
        // Gemini CLI is retired: an older server still lists it, with its sign-in (`HerdrRetiredProgram`).
        for program in programs ?? [] where program.id != "gemini" && !HerdrRetiredProgram.isRetired(name: program.template ?? "") {
            let isCodex = program.id == "codex"
            let template = isCodex ? program.templateName : program.template
            let preparationNeeded = isCodex ? program.authoritativePreparationNeeded : nil
            let canUpdate = program.installed && canUpdateAi && program.canUpdate == true
            let updateAvailable = program.installed && program.updateAvailable == true
            if let template { listed.insert(template) }
            if !program.installed {
                let canInstall = verifiedInstall && program.canInstall == true
                let how = program.manualInstallInstructions(verifiedInventory: verifiedInstall)
                rows.append(HerdrAIRow(id: program.id, name: program.name, template: isCodex ? template : nil, state: .notInstalled(canInstall: canInstall, how: how), preparationNeeded: preparationNeeded, needsWorkspaceUpdate: !verifiedInstall || !canAdd))
            } else if let template, program.templateWritten != false, offer?.program(template) != nil || offer == nil {
                rows.append(HerdrAIRow(id: program.id, name: program.name, template: template, state: state(template: template), preparationNeeded: preparationNeeded, canAdd: canAdd, needsWorkspaceUpdate: preparationNeeded == true && !canAdd, installedVersion: program.installedVersion, latestVersion: program.latestVersion, updateAvailable: updateAvailable, canUpdate: canUpdate))
            } else {
                rows.append(HerdrAIRow(id: program.id, name: program.name, template: template, state: .notAdded, preparationNeeded: preparationNeeded, canAdd: canAdd, needsWorkspaceUpdate: !canAdd, installedVersion: program.installedVersion, latestVersion: program.latestVersion, updateAvailable: updateAvailable, canUpdate: canUpdate))
            }
        }
        for program in offer?.programs ?? [] where !listed.contains(program.template) {
            rows.append(HerdrAIRow(id: program.template, name: offer?.label(program) ?? program.name, template: program.template, state: state(template: program.template), preparationUnverified: program.template == "swarmhub-codex" && inventoryReadFailed, needsWorkspaceUpdate: missingInventoryRoute))
        }
        return rows
    }
}

/// The last authoritative Codex preparation result within one workspace session.
struct HerdrCodexPreparation: Equatable {
    var needed: Bool? = nil
    var steps: [HerdrLocalReport.FirstTime] = []

    mutating func record(_ answer: HerdrClient.ServerAIs, codexMutation: Bool = false) {
        let reported = answer.programs.first(where: { $0.id == "codex" })?.authoritativePreparationNeeded
        let details = codexMutation ? answer.preparation ?? [] : []
        let needed: Bool?
        if details.contains(where: { !$0.done }) {
            needed = true
        } else if let reported {
            needed = reported
        } else {
            needed = details.contains { $0.id == "codex" && $0.done } ? false : nil
        }
        record(needed: needed, steps: details)
    }

    mutating func record(needed: Bool?, steps: [HerdrLocalReport.FirstTime] = []) {
        guard let needed else { return }
        self.needed = needed
        if !steps.isEmpty && (!needed || steps.contains(where: { !$0.done }) || !self.steps.contains(where: { !$0.done })) {
            self.steps = steps
        }
        if !needed { self.steps.removeAll { !$0.done } }
    }
}

extension AppStore {
    /// Reads what the wizard's "Your AIs" step shows for `server`: its AI programs and, for each one bots can start,
    /// whether it is signed in. A server that cannot say either gets a row per program it offers.
    func readServerAIs(on server: HerdrServer, key: String?, offer: HerdrOffer?, refresh: Bool = false) async -> [HerdrAIRow] {
        guard let client = try? herdrClient(for: server, token: key) else {
            return HerdrAIRow.rows(programs: nil, offer: offer, accounts: [:], failed: Set(offer?.programs.map(\.template) ?? []), inventoryReadFailed: true)
        }
        let inventory: HerdrClient.ServerAIs?
        let missingInventoryRoute: Bool
        do {
            inventory = try await client.serverAIs(refresh: refresh)
            missingInventoryRoute = false
        } catch {
            inventory = nil
            if case .http(404, _)? = error as? HerdrClient.Failure {
                missingInventoryRoute = true
            } else {
                missingInventoryRoute = false
            }
        }
        let programs = inventory?.programs
        let templates = Set((programs ?? []).filter(\.installed).compactMap { $0.id == "codex" ? $0.templateName : $0.template } + (offer?.programs.map(\.template) ?? []))
        let (accounts, failed) = await withTaskGroup(of: (String, HerdrClient.RuntimeAccount?).self) { group in
            for template in templates {
                group.addTask {
                    do { return (template, try await client.runtimeAccount(template: template)) }
                    catch HerdrClient.Failure.http(404, _) { return (template, .init(state: .unreported)) }
                    catch { return (template, nil) }
                }
            }
            var found: [String: HerdrClient.RuntimeAccount?] = [:]
            var failures: Set<String> = []
            for await (template, account) in group {
                if let account { found[template] = account } else { failures.insert(template) }
            }
            return (found, failures)
        }
        return HerdrAIRow.rows(programs: programs, offer: offer, accounts: accounts, failed: failed, verifiedInstall: inventory?.verifiedInstall == true, canAdd: inventory?.canAddAi == true, canUpdateAi: inventory?.canUpdateAi == true, missingInventoryRoute: missingInventoryRoute, inventoryReadFailed: inventory == nil && !missingInventoryRoute)
    }
}
