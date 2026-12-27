import SwiftUI

extension HerdrClient {
    struct ServerAIs: Decodable, Sendable, Equatable {
        struct ManagedAccount: Decodable, Sendable, Equatable, Identifiable {
            let id: String
            let program: String
            let label: String
            let templateName: String
            let signInStatus: String

            func displayState(live: RuntimeAccount?) -> RuntimeAccount.State {
                // Older inventories inferred signed_in from a credential file alone.
                live?.state ?? (signInStatus == "signed_out" ? .signedOut : .unreported)
            }
        }

        struct AccountLabel: Encodable {
            let label: String
        }

        struct AccountList: Decodable, Sendable {
            let supportsMultipleAccounts: Bool
            let accounts: [ManagedAccount]
        }

        struct UpdateReceipt: Decodable, Sendable, Equatable {
            let id: String
            var previousVersion: String? = nil
            var installedVersion: String? = nil
            let updated: Bool
            let message: String
        }

        struct Program: Decodable, Sendable, Equatable, Identifiable {
            let id: String
            let name: String
            let installed: Bool
            var template: String? = nil
            var templateWritten: Bool? = nil
            var canInstall: Bool? = nil
            var preparationNeeded: Bool? = nil
            var installedVersion: String? = nil
            var latestVersion: String? = nil
            var updateAvailable: Bool? = nil
            var canUpdate: Bool? = nil
            let how: String
            var firstTime: String? = nil
            var supportsMultipleAccounts: Bool? = nil
            var accounts: [ManagedAccount]? = nil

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
                case "antigravity": return "Install Antigravity CLI (agy) with `curl -fsSL https://antigravity.google/cli/install.sh | bash`."
                default: return how
                }
            }

            var signInInstructions: String {
                switch id {
                case "opencode":
                    return "Configure and test your provider in OpenCode V2.3 or later on the workspace host."
                case "claude", "codex", "antigravity":
                    let command = id == "claude" ? "claude auth login" : id == "codex" ? "codex login --device-auth" : "agy"
                    return "If sign-in is needed, use Sign In here or run \(command) as the workspace user on the host."
                default:
                    return "Complete provider setup and any first-run prompts on the workspace host."
                }
            }
        }

        let programs: [Program]
        var canAddAi: Bool? = nil
        var verifiedInstall: Bool? = nil
        var canUpdateAi: Bool? = nil
        var preparation: [HerdrLocalReport.FirstTime]? = nil
        var update: UpdateReceipt? = nil
    }

    func serverAIs(refresh: Bool = false) async throws -> ServerAIs {
        try await get(refresh ? "/api/ais?refresh=1" : "/api/ais")
    }

    func addServerAI(_ id: String) async throws -> ServerAIs {
        try await post(aiPath(id), [:], timeout: 90)
    }

    /// The server gives a download that keeps moving up to an hour, and ends one that stalls much sooner.
    func installServerAI(_ id: String) async throws -> ServerAIs {
        try await post(aiPath(id) + "/install", [:], timeout: 3_700)
    }

    /// How far the installation of an AI on the server is. All nil when none runs there.
    struct AIInstallProgress: Decodable, Sendable, Equatable {
        /// "downloading", then "installing".
        var stage: String? = nil
        var downloadedBytes: Int64? = nil
        var totalBytes: Int64? = nil
    }

    func serverAIInstallProgress(_ id: String) async throws -> AIInstallProgress {
        try await get(aiPath(id) + "/progress")
    }

    func updateServerAI(_ id: String) async throws -> ServerAIs {
        try await post(aiPath(id) + "/update", [:], timeout: 330)
    }

    func managedAIAccounts(_ program: String) async throws -> ServerAIs.AccountList {
        try await get(aiPath(program) + "/accounts")
    }

    func addAIAccount(_ program: String, label: String) async throws -> ServerAIs.ManagedAccount {
        let body = try JSONEncoder().encode(ServerAIs.AccountLabel(label: label))
        return try await send(request(aiPath(program) + "/accounts", method: "POST", body: body))
    }

    func renameAIAccount(_ account: ServerAIs.ManagedAccount, label: String) async throws -> ServerAIs.ManagedAccount {
        let path = try accountPath(account)
        let body = try JSONEncoder().encode(ServerAIs.AccountLabel(label: label))
        return try await send(request(path, method: "PATCH", body: body))
    }

    func removeAIAccount(_ account: ServerAIs.ManagedAccount) async throws {
        struct Receipt: Decodable { let removed: Bool }
        let _: Receipt = try await send(request(accountPath(account), method: "DELETE", body: nil))
    }

    private func accountPath(_ account: ServerAIs.ManagedAccount) throws -> String {
        guard account.id.range(of: #"\A[a-f0-9]{12}\z"#, options: .regularExpression) != nil
        else { throw Failure.invalidURL }
        return try aiPath(account.program) + "/accounts/" + account.id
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
    struct CheckFeedback: Equatable, Sendable {
        let found: Bool
        let message: String
    }

    nonisolated static func showsDirectSignIn(for account: HerdrClient.RuntimeAccount?) -> Bool {
        guard let account, account.signIn == true else { return false }
        return account.state == .signedOut || account.state == .unreported
    }

    nonisolated static func checkInstallationResult(for program: HerdrClient.ServerAIs.Program, inventory: HerdrClient.ServerAIs?, serverName: String) -> CheckFeedback {
        if let updated = inventory?.programs.first(where: { $0.id == program.id }), updated.installed {
            return CheckFeedback(found: true, message: "\(program.name) was detected on \(serverName).")
        }
        if let updated = inventory?.programs.first(where: { $0.id == program.id }),
           updated.how.localizedCaseInsensitiveContains("could not report a supported version") {
            return CheckFeedback(found: false, message: "\(program.name) was found on \(serverName), but could not report a supported version.")
        }
        return CheckFeedback(found: false, message: "\(program.name) was not found on \(serverName)’s workspace PATH yet.")
    }

    private typealias ManagedAccount = HerdrClient.ServerAIs.ManagedAccount
    private struct AccountEdit {
        let program: String
        let account: ManagedAccount?
    }
    @State private var accountEdit: AccountEdit?
    @State private var accountLabel = ""
    @State private var accountToRemove: ManagedAccount?
    @State private var changingAccount = false

    @State private var inventory: HerdrClient.ServerAIs?
    @State private var templates: [String: HerdrClient.Template] = [:]
    @State private var accounts: [String: HerdrClient.RuntimeAccount] = [:]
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
    @State private var missingUpdateRoute = false
    @State private var scanning = false
    @State private var checkingProgramID: String?
    @State private var updatingProgramID: String?
    @State private var checkFeedback: [String: CheckFeedback] = [:]
    @State private var updateFeedback: [String: CheckFeedback] = [:]
    private struct SignInRequest: Equatable {
        let id = UUID()
        let template: String
        let ticket: UUID
    }

    @StateObject private var signIn = RuntimeSignInState()
    @State private var signInRequest: SignInRequest?
    @State private var visit = UUID()

    private var signingInTemplate: String? { signInRequest?.template }

    private var changing: Bool { store.serversChangingAIs.contains(server.id) }
    private var busy: Bool { scanning || changing || changingAccount || updatingProgramID != nil }
    private var canAdd: Bool { inventory?.canAddAi == true && !missingAddRoute }
    private var canUpdateAI: Bool { inventory?.canUpdateAi == true && !missingUpdateRoute }
    private var needsUpdate: Bool {
        olderServer || missingAddRoute || missingInstallRoute || missingUpdateRoute || (inventory.map {
            $0.canAddAi != true || ($0.verifiedInstall != true && $0.programs.contains { !$0.installed })
        } ?? false)
    }
    private var host: String { server.kind == .local ? "this Mac (\(server.name))" : server.name }

    var body: some View {
        SettingBlock(title: "AIs on \(server.name)") {
            VStack(alignment: .leading, spacing: 12) {
                if busy {
                    StatusCard(kind: .working, title: updatingProgramID != nil ? "Updating AI CLI on \(server.name)…" : changing ? "Preparing AI on \(server.name)…" : "Scanning \(server.name) for AIs…")
                }
                if let problem {
                    StatusCard(kind: .warning, title: "AI setup on \(server.name) needs attention.", detail: problem)
                }
                if let signInError = signIn.errorMessage {
                    StatusCard(kind: .warning, title: "Sign-in needs attention.", detail: signInError)
                }
                if let receipt { StatusCard(kind: .good, title: receipt) }
                if olderServer {
                    StatusCard(kind: .info, title: "Update the workspace on \(server.name) to manage its AIs, then scan again.")
                } else if inventory != nil, !canAdd {
                    Text("Update the workspace on \(server.name) to register installed AIs here, then scan again.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if missingUpdateRoute {
                    Text("Update the workspace on \(server.name) to update installed AIs here, then scan again.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if needsUpdate {
                    Text("Update the workspace on \(server.name) to check which AIs it can install.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                    Button(problem != nil || needsUpdate ? "Retry scan" : "Scan again") { scan() }.disabled(busy)
                    if inventory != nil {
                        Button("Check for updates") { scan(refreshVersions: true) }.disabled(busy)
                    }
                    if needsUpdate { SettingsPaneButton(title: "Software Update…", pane: .updates) }
                    if problem != nil, let openConnection { Button("Connection Settings", action: openConnection) }
                    if server.kind == .local, !store.herdrConfigured, inventory == nil {
                        Button("Set Up Server…") { store.openSetup(openWindow: openWindow) }
                    }
                }
                if let inventory {
                    let programs = inventory.programs.filter {
                        $0.supportsMultipleAccounts == true || ($0.id != "gemini" && !HerdrRetiredProgram.isRetired(name: $0.template ?? ""))
                    }
                    if programs.isEmpty {
                        Text("This workspace reported no supported AI programs.").foregroundStyle(.secondary)
                    }
                    ForEach(programs) { program in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 8) {
                                Text(program.name).font(.headline)
                                if let version = program.installedVersion, program.installed {
                                    Text("v\(version)")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if program.id != "gemini" { action(for: program).disabled(!inventoryCurrent) }
                            }
                            if program.installed, program.id != "gemini" {
                                cliUpdateRow(for: program)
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
                            if let feedback = checkFeedback[program.id] {
                                Label(feedback.message, systemImage: feedback.found ? "checkmark.circle.fill" : "exclamationmark.circle")
                                    .font(.callout)
                                    .foregroundStyle(feedback.found ? AppColor.good : AppColor.caution)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .textSelection(.enabled)
                            }
                            if program.installed && program.id != "gemini" {
                                if let note = program.firstTime,
                                   !steps.contains(where: \.done) {
                                    Text(note).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                                }
                                accountFooter(for: program)
                            }
                            if program.supportsMultipleAccounts == true {
                                managedAccounts(for: program)
                            }
                        }.appleCard(padding: 12)
                    }
                }
            }
        }
        .alert(accountEdit?.account == nil ? "Add AI account" : "Rename AI account", isPresented: Binding(
            get: { accountEdit != nil }, set: { if !$0 { accountEdit = nil } }
        ), presenting: accountEdit) { edit in
            TextField("Account label", text: $accountLabel)
            Button("Cancel", role: .cancel) {}
            Button("Save") {
                let label = accountLabel
                changeAccount { client in
                    if let account = edit.account {
                        _ = try await client.renameAIAccount(account, label: label)
                        return nil
                    }
                    return try await client.addAIAccount(edit.program, label: label).templateName
                }
            }.disabled(accountLabel.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .confirmationDialog("Remove this AI account and its sign-in?", isPresented: Binding(
            get: { accountToRemove != nil }, set: { if !$0 { accountToRemove = nil } }
        ), presenting: accountToRemove) { account in
            Button("Remove", role: .destructive) {
                changeAccount { client in
                    try await client.removeAIAccount(account)
                    return nil
                }
            }
        }
        .sheet(item: $signIn.sheet, onDismiss: { scan() }) { start in
            AISignInSheet(server: server, start: start) { scan() }
        }
        .task(id: signInRequest) {
            guard let request = signInRequest else { return }
            defer { if signInRequest == request { signInRequest = nil } }
            await signIn.begin {
                guard isCurrent(request.ticket) else { throw CancellationError() }
                var client = try store.herdrClient(for: server)
                client.beforeMutation = {
                    guard isCurrent(request.ticket) else { throw CancellationError() }
                }
                let result = try await client.startSignIn(template: request.template, localBrowser: server.kind == .local)
                guard isCurrent(request.ticket) else { throw CancellationError() }
                return result
            } announce: { message in
                AccessibilityNotification.Announcement(message).post()
            }
        }
        .onChange(of: server) { _, _ in
            visit = UUID()
            signInRequest = nil
            resetUpdateState()
        }
        .onDisappear {
            visit = UUID()
            signInRequest = nil
            resetUpdateState()
        }
        .task(id: changing) {
            if store.launchWorkEnabled, !changing, !inventoryCurrent, problem == nil, !olderServer {
                await refresh(ticket: visit)
            }
        }
    }

    @ViewBuilder private func action(for program: HerdrClient.ServerAIs.Program) -> some View {
        if program.installed {
            if isAvailable(program) {
                let account = account(for: program)
                if account?.state == .signedOut, account?.signIn == true, let templateName = program.templateName {
                    Label("Signed out", systemImage: "key").foregroundStyle(AppColor.caution)
                    Button(signingInTemplate == templateName ? "Starting…" : "Sign In") {
                        startSignIn(template: templateName)
                    }
                    .buttonStyle(.appleProminent)
                    .disabled(busy || signingInTemplate != nil)
                } else {
                    Label("Added", systemImage: "checkmark.circle").foregroundStyle(.secondary)
                    if account?.state == .unreported, account?.signIn == true, let templateName = program.templateName {
                        Button(signingInTemplate == templateName ? "Starting…" : "Sign In") {
                            startSignIn(template: templateName)
                        }
                        .disabled(busy || signingInTemplate != nil)
                    }
                }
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

    @ViewBuilder private func managedAccounts(for program: HerdrClient.ServerAIs.Program) -> some View {
        ForEach(program.accounts ?? []) { account in
            let status = accounts[account.templateName]
            let state = account.displayState(live: status)
            HStack {
                VStack(alignment: .leading) {
                    Text(account.label)
                    if state == .signedIn {
                        Label(status?.billing.map { "Signed in · \($0)" } ?? "Signed in", systemImage: "checkmark.circle.fill")
                            .font(.callout).foregroundStyle(AppColor.good)
                    } else {
                        Text(state == .signedOut ? "Signed out" : "Sign-in status unavailable")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Button("Sign In") { startSignIn(template: account.templateName) }
                    .disabled(signingInTemplate != nil)
                Button("Rename…") {
                    accountLabel = account.label
                    accountEdit = AccountEdit(program: program.id, account: account)
                }
                Button("Remove…") { accountToRemove = account }
            }.disabled(busy || !inventoryCurrent)
        }
        Button("Add account…") {
            accountLabel = ""
            accountEdit = AccountEdit(program: program.id, account: nil)
        }.disabled(busy || !inventoryCurrent || !program.installed)
    }

    private func changeAccount(_ operation: @escaping @MainActor (HerdrClient) async throws -> String?) {
        guard !busy else { return }
        changingAccount = true
        problem = nil
        let ticket = visit
        Task {
            defer { changingAccount = false }
            do {
                var client = try store.herdrClient(for: server)
                client.beforeMutation = {
                    guard isCurrent(ticket) else { throw CancellationError() }
                }
                let template = try await operation(client)
                guard isCurrent(ticket) else { return }
                if let template { startSignIn(template: template) }
                changingAccount = false
                scan()
            } catch {
                if isCurrent(ticket) { problem = error.localizedDescription }
            }
        }
    }

    @ViewBuilder private func accountFooter(for program: HerdrClient.ServerAIs.Program) -> some View {
        let account = account(for: program)
        if let account, isAvailable(program) {
            switch account.state {
            case .signedIn:
                let label = account.billing.map { "Signed in · \($0)" } ?? "Signed in"
                Label(label, systemImage: "checkmark.circle.fill")
                    .font(.callout).foregroundStyle(AppColor.good)
            case .signedOut:
                if account.signIn == true {
                    Text("Sign in to \(program.name) above so bots can use it on \(server.name).")
                        .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                } else {
                    Text(program.signInInstructions).font(.callout).foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            case .unreported:
                Text(program.signInInstructions).font(.callout).foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
        } else {
            Text(program.signInInstructions).font(.callout).foregroundStyle(.secondary)
                .textSelection(.enabled)
        }
    }

    private func account(for program: HerdrClient.ServerAIs.Program) -> HerdrClient.RuntimeAccount? {
        program.templateName.flatMap { accounts[$0] }
    }

    private func startSignIn(template: String) {
        guard signInRequest == nil else { return }
        signInRequest = SignInRequest(template: template, ticket: visit)
    }

    private func canInstall(_ program: HerdrClient.ServerAIs.Program) -> Bool {
        !missingInstallRoute && inventory?.verifiedInstall == true && program.canInstall == true
    }

    private func manualInstallation(for program: HerdrClient.ServerAIs.Program) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(installationGuide(for: program))
                .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
            HStack(spacing: 8) {
                Button("Check installation") { checkInstallation(for: program) }.disabled(busy)
                if checkingProgramID == program.id && scanning {
                    ProgressView().controlSize(.small)
                    Text("Checking…").font(.callout).foregroundStyle(.secondary)
                }
            }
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

    @ViewBuilder private func cliUpdateRow(for program: HerdrClient.ServerAIs.Program) -> some View {
        if updatingProgramID == program.id {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text("Updating \(program.name)… Active bot sessions stay running.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        } else if program.updateAvailable == true, let installed = program.installedVersion, let latest = program.latestVersion {
            HStack(spacing: 8) {
                Label("Update available: \(installed) → \(latest)", systemImage: "arrow.down.circle")
                    .font(.callout.weight(.medium))
                    .foregroundStyle(AppColor.plum)
                Spacer(minLength: 4)
                if canUpdateAI, program.canUpdate == true {
                    Button("Update") { updateCLI(program) }
                        .controlSize(.small)
                        .disabled(busy || !inventoryCurrent)
                }
            }
        }
        if let feedback = updateFeedback[program.id] {
            Label(feedback.message, systemImage: feedback.found ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                .font(.callout)
                .foregroundStyle(feedback.found ? AppColor.good : AppColor.caution)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        }
    }

    private func scan(refreshVersions: Bool = false) {
        let ticket = visit
        Task { await refresh(ticket: ticket, refreshVersions: refreshVersions) }
    }

    private func resetUpdateState() {
        updatingProgramID = nil
        updateFeedback = [:]
        missingUpdateRoute = false
    }

    private func updateCLI(_ program: HerdrClient.ServerAIs.Program) {
        guard !busy, canUpdateAI, program.canUpdate == true else { return }
        let ticket = visit
        let serverID = server.id
        store.serversChangingAIs.insert(serverID)
        updatingProgramID = program.id
        problem = nil
        receipt = nil
        updateFeedback.removeValue(forKey: program.id)
        Task {
            defer {
                store.serversChangingAIs.remove(serverID)
                if isCurrent(ticket), updatingProgramID == program.id {
                    updatingProgramID = nil
                }
            }
            do {
                var client = try store.herdrClient(for: server)
                client.beforeMutation = {
                    guard isCurrent(ticket) else { throw CancellationError() }
                }
                let answer = try await client.updateServerAI(program.id)
                guard isCurrent(ticket) else { return }
                takeInventory(answer)
                try? await refreshWorkspaceAndAccounts(using: client, ticket: ticket)
                guard isCurrent(ticket) else { return }
                store.serverAIRevision += 1
                let message = answer.update?.message ?? "Updated \(program.name)."
                updateFeedback[program.id] = CheckFeedback(found: true, message: message)
            } catch {
                guard isCurrent(ticket) else { return }
                if (error as? HerdrClient.Failure)?.isMissingAIMutationRoute == true {
                    missingUpdateRoute = true
                    updateFeedback[program.id] = CheckFeedback(found: false, message: "CLI updates require a newer workspace version on \(server.name).")
                } else {
                    updateFeedback[program.id] = CheckFeedback(found: false, message: error.localizedDescription)
                }
            }
        }
    }

    private func checkInstallation(for program: HerdrClient.ServerAIs.Program) {
        let ticket = visit
        Task { await refresh(ticket: ticket, checkingProgram: program) }
    }

    private func change(_ program: HerdrClient.ServerAIs.Program, install: Bool) {
        let ticket = visit
        Task { await refresh(ticket: ticket, program: program, install: install) }
    }

    private func isCurrent(_ ticket: UUID) -> Bool {
        !Task.isCancelled && visit == ticket && store.theHerdrServer == server
    }

    private func refresh(ticket: UUID, program: HerdrClient.ServerAIs.Program? = nil, install: Bool = false, checkingProgram: HerdrClient.ServerAIs.Program? = nil, refreshVersions: Bool = false) async {
        guard !busy, isCurrent(ticket) else { return }
        if program != nil { store.serversChangingAIs.insert(server.id) } else { scanning = true }
        checkingProgramID = checkingProgram?.id
        defer {
            if program != nil { store.serversChangingAIs.remove(server.id) } else { scanning = false }
            checkingProgramID = nil
        }
        problem = nil
        receipt = nil
        if let program {
            preparation = []
            preparationID = nil
            checkFeedback.removeValue(forKey: program.id)
        }
        if let checkingProgram {
            checkFeedback.removeValue(forKey: checkingProgram.id)
        } else if program == nil {
            checkFeedback = [:]
        }
        inventoryCurrent = false
        if program == nil {
            missingAddRoute = false
            missingInstallRoute = false
            missingUpdateRoute = false
            if refreshVersions { updateFeedback = [:] }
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
                let answer = try await client.serverAIs(refresh: refreshVersions)
                guard isCurrent(ticket) else { return }
                takeInventory(answer)
                for program in answer.programs where program.installed && program.id != checkingProgram?.id {
                    checkFeedback.removeValue(forKey: program.id)
                }
                if let checkingProgram {
                    checkFeedback[checkingProgram.id] = Self.checkInstallationResult(for: checkingProgram, inventory: answer, serverName: server.name)
                }
            }
            try await refreshWorkspaceAndAccounts(using: client, ticket: ticket, codexMutation: codexMutation)
            guard isCurrent(ticket) else { return }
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
                accounts = [:]
            } else {
                inventoryCurrent = false
                let detail = error.localizedDescription
                problem = problem.map { $0 + "\n" + detail } ?? detail
                if let checkingProgram, checkFeedback[checkingProgram.id] == nil {
                    checkFeedback[checkingProgram.id] = CheckFeedback(found: false, message: "Could not check \(checkingProgram.name): \(detail)")
                }
            }
        }
    }

    private func refreshWorkspaceAndAccounts(using client: HerdrClient, ticket: UUID, codexMutation: Bool = false) async throws {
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
            let managedNames = (inventory?.programs ?? []).flatMap { ($0.accounts ?? []).map(\.templateName) }
            let templatesToCheck = Set((inventory?.programs ?? []).compactMap { prog -> String? in
                guard isAvailable(prog) else { return nil }
                return prog.templateName
            } + managedNames)
            if !templatesToCheck.isEmpty {
                let accountClient = client
                let fetched = await withTaskGroup(of: (String, HerdrClient.RuntimeAccount?).self) { group in
                    for name in templatesToCheck {
                        group.addTask {
                            (name, try? await accountClient.runtimeAccount(template: name))
                        }
                    }
                    var result: [String: HerdrClient.RuntimeAccount] = [:]
                    for await (name, account) in group {
                        if let account { result[name] = account }
                    }
                    return result
                }
                guard isCurrent(ticket) else { return }
                accounts = fetched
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
        accounts = [:]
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
