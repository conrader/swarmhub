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

    /// A bot can run on it now: signed in, or added where nothing tells otherwise.
    var usable: Bool {
        switch state {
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
    static func rows(programs: [HerdrClient.ServerAIs.Program]?, offer: HerdrOffer?, accounts: [String: HerdrClient.RuntimeAccount?], failed: Set<String> = []) -> [HerdrAIRow] {
        func state(template: String) -> State {
            if failed.contains(template) {
                return .failed("Sign-in not verified. Check the connection and try again.")
            }
            guard let account = accounts[template] ?? nil else { return .unknown(canSignIn: false) }
            switch account.state {
            case .signedIn: return .signedIn
            case .signedOut: return .signedOut(canSignIn: account.signIn == true)
            case .unreported: return .unknown(canSignIn: account.signIn == true)
            }
        }
        var rows: [HerdrAIRow] = []
        var listed = Set<String>()
        // Gemini CLI is retired: an older server still lists it, with its sign-in (`HerdrRetiredProgram`).
        for program in programs ?? [] where program.id != "gemini" && !HerdrRetiredProgram.isRetired(name: program.template ?? "") {
            let template = program.template
            if let template { listed.insert(template) }
            if !program.installed {
                rows.append(HerdrAIRow(id: program.id, name: program.name, state: .notInstalled(canInstall: program.canInstall == true, how: program.how)))
            } else if let template, program.templateWritten != false, offer?.program(template) != nil || offer == nil {
                rows.append(HerdrAIRow(id: program.id, name: program.name, template: template, state: state(template: template)))
            } else {
                rows.append(HerdrAIRow(id: program.id, name: program.name, template: template, state: .notAdded))
            }
        }
        for program in offer?.programs ?? [] where !listed.contains(program.template) {
            rows.append(HerdrAIRow(id: program.template, name: offer?.label(program) ?? program.name, template: program.template, state: state(template: program.template)))
        }
        return rows
    }
}

extension AppStore {
    /// Reads what the wizard's "Your AIs" step shows for `server`: its AI programs and, for each one bots can start,
    /// whether it is signed in. A server that cannot say either gets a row per program it offers.
    func readServerAIs(on server: HerdrServer, key: String?, offer: HerdrOffer?) async -> [HerdrAIRow] {
        guard let client = try? herdrClient(for: server, token: key) else {
            return HerdrAIRow.rows(programs: nil, offer: offer, accounts: [:], failed: Set(offer?.programs.map(\.template) ?? []))
        }
        let programs = try? await client.serverAIs().programs
        let templates = Set((programs ?? []).filter(\.installed).compactMap(\.template) + (offer?.programs.map(\.template) ?? []))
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
        return HerdrAIRow.rows(programs: programs, offer: offer, accounts: accounts, failed: failed)
    }
}
