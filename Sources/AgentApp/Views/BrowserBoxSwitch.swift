import SwiftUI

/// The server's Browser Box On/Off (`GET`/`POST /api/browser-box`), so nobody needs `swarmhub-herdr service browser
/// enable` in a terminal on the server. Settings → Servers shows it as a switch; a bot's Desktop tab offers "Turn on…"
/// while it is off. Turning on over rootful Docker asks first, then sends `allow_rootful`. A refusal stays beside the
/// control (never the app's alert).
@MainActor final class BrowserBoxSwitch: ObservableObject {
    static let olderServer = "Update this server to use Browser Box."
    static let rootfulQuestion = "Docker on this server runs as root. The box is still isolated: its Chrome can’t reach this server or your network. Turn on?"
    /// One bot per server has the browser: the main bot, unless the person chose another here ("Browser bot"). Its
    /// tool is registered whether the box is on or off (`browser_box::browser_for`), so turning on needs no restart.
    static let turnedOn = "The Browser Box is on. The browser bot has it; its box starts the first time it is used."
    static let turnedOff = "The Browser Box is off. Running boxes were stopped; bots keep their browser profiles for when it is on again."

    @Published private(set) var status: HerdrClient.BrowserBoxServer?
    /// The server has no switch (older than workspace server 0.2.60).
    @Published private(set) var hidden = false
    @Published private(set) var busy = false
    @Published var problem: String?
    @Published private(set) var note: String?
    @Published var confirmingRootful = false
    private var rootfulApproval: (daemon: String, target: String)?

    var rootfulMessage: String {
        guard let approval = rootfulApproval else { return Self.rootfulQuestion }
        return Self.rootfulQuestion + "\n\nDocker target: \(approval.target) · \(approval.daemon.prefix(12))"
    }
    /// The bot the person picked as the browser bot, waiting for their yes (`confirmBrowserBot`).
    @Published private(set) var proposedBrowserBot: String?
    /// The store's client for the server, set once a view is mounted.
    var client: @MainActor () throws -> HerdrClient = { throw HerdrClient.Failure.invalidURL }

    func load() async {
        do {
            let next = try await client().browserBoxServer()
            status = next
            hidden = next == nil
            problem = nil
        } catch {
            problem = error.localizedDescription
        }
    }

    /// On over rootful Docker asks first (`confirmRootful` then sends it); everything else is sent at once.
    func turn(on: Bool) async {
        guard !busy else { return }
        problem = nil; note = nil
        if status == nil, !hidden { await load() }
        if hidden { problem = Self.olderServer; return }
        guard let status else { return }
        if on, status.rootful {
            askRootful(status)
            return
        }
        await send(on: on, approvedDaemon: nil)
    }

    private func askRootful(_ observed: HerdrClient.BrowserBoxServer) {
        guard let daemon = observed.daemon, let target = observed.dockerTarget else {
            problem = "This server did not report a verified Docker target. Update the server or enable Browser Box from its terminal with an explicit Docker selection."
            return
        }
        rootfulApproval = (daemon, target)
        confirmingRootful = true
    }

    func confirmRootful() async {
        guard !busy, let approval = rootfulApproval else { return }
        cancelRootful()
        await send(on: true, approvedDaemon: approval.daemon)
    }

    func cancelRootful() {
        confirmingRootful = false
        rootfulApproval = nil
    }

    // MARK: Browser bot

    /// A change of holder the person confirmed: the store closes `from`'s box window and connection.
    struct Move: Equatable { let from: String?; let to: String? }

    /// A bot the picker lists, with what may suggest it for browser work.
    struct Candidate: Equatable { let id: String; let name: String; let mission: String? }

    /// The picker's choice: nothing changes until the person says yes.
    func propose(bot: String?) {
        guard status?.bot != bot else { return }
        proposedBrowserBot = bot
    }

    func cancelBrowserBot() { proposedBrowserBot = nil }

    /// Sends the confirmed choice over the person's route; nil when nothing changed.
    func confirmBrowserBot() async -> Move? {
        guard let to = proposedBrowserBot else { return nil }
        proposedBrowserBot = nil
        let from = status?.bot
        busy = true
        defer { busy = false }
        problem = nil; note = nil
        do {
            status = try await client().setBrowserBoxHolder(bot: to)
            return Move(from: from, to: status?.bot)
        } catch BrowserBox.Failure.notOnServer {
            problem = Self.olderServer
        } catch {
            problem = error.localizedDescription
        }
        return nil
    }

    /// A bot whose name or mission mentions browser use, offered beside the picker; never chosen by itself.
    nonisolated static func suggestion(among bots: [Candidate], holder: String?) -> String? {
        guard !bots.contains(where: { $0.id == holder && mentionsBrowser($0) }) else { return nil }
        return bots.first { $0.id != holder && mentionsBrowser($0) }?.id
    }

    private nonisolated static func mentionsBrowser(_ bot: Candidate) -> Bool {
        ([bot.name] + [bot.mission].compactMap { $0 }).contains { $0.range(of: "browser", options: .caseInsensitive) != nil }
    }

    private func send(on: Bool, approvedDaemon: String?) async {
        busy = true
        defer { busy = false }
        do {
            status = try await client().setBrowserBox(enabled: on, approvedDaemon: approvedDaemon)
            note = on ? Self.turnedOn : Self.turnedOff
        } catch BrowserBox.Failure.notOnServer {
            hidden = true
            problem = Self.olderServer
        } catch HerdrClient.Failure.http(409, let why) where on && approvedDaemon == nil && BrowserBox.isRootfulRefusal(why) {
            await load()
            if let status, status.rootful {
                askRootful(status)
            } else if problem == nil {
                problem = BrowserBox.inAppWords(why)
            }
        } catch {
            problem = BrowserBox.inAppWords(error.localizedDescription)
        }
    }
}

extension View {
    /// The question before turning the box on over rootful Docker.
    func browserBoxRootfulQuestion(_ model: BrowserBoxSwitch) -> some View {
        confirmationDialog("Turn on the Browser Box?",
                           isPresented: Binding(get: { model.confirmingRootful }, set: { model.confirmingRootful = $0 })) {
            Button("Turn On") { Task { await model.confirmRootful() } }
            Button("Cancel", role: .cancel) { model.cancelRootful() }
        } message: {
            Text(model.rootfulMessage)
        }
    }
}

/// What the switch is doing, or said, under its control: progress, the server's refusal (inline), or what happens next.
struct BrowserBoxSwitchNotes: View {
    @ObservedObject var model: BrowserBoxSwitch
    var body: some View {
        if model.busy {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text(model.status?.enabled == true ? "Turning off and stopping running boxes…" : "Turning on… Getting the box’s image ready can take a few minutes.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        if let problem = model.problem {
            Text(problem).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                .accessibilityIdentifier("browserBox.switch.problem")
        }
        if let note = model.note {
            Text(note).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Settings → Servers: the Browser Box row (On/Off, the runtime found, what to install when none was).
struct BrowserBoxServerBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @StateObject private var model = BrowserBoxSwitch()

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.hidden {
                SettingBlock(title: "Browser Box", detail: BrowserBoxSwitch.olderServer) { EmptyView() }
                    .padding(.top, AppleMetrics.groupSpacing)
            } else if let status = model.status {
                VStack(alignment: .leading, spacing: 6) {
                    SettingSwitch(title: "Browser Box", detail: detail(status),
                                  isOn: Binding(get: { status.enabled }, set: { on in Task { await model.turn(on: on) } }))
                        .disabled(model.busy || (!status.enabled && !status.canTurnOn))
                    if let advice = status.installAdvice, !status.enabled {
                        Text(advice).font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                    }
                    if let why = status.isolationProblem, status.runtime != nil || status.install == nil || status.workspaceData == nil {
                        Text(BrowserBox.inAppWords(why)).font(.callout).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                    }
                    if let data = status.workspaceData, status.legacyRecovery {
                        Text("Workspace data directory for recovery: \(data)")
                            .font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                    }
                    if let data = status.workspaceData, !status.enabled, !status.legacyRecovery {
                        DisclosureGroup("Choose a Docker context on the server") {
                            Text("As the account running this server, set SWARMHUB_DATA_DIR to \(data) and run swarmhub-herdr service browser enable --docker-context NAME. Then refresh this status.")
                                .font(.callout).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                            Button("Refresh Browser Box status") { Task { await model.load() } }
                                .disabled(model.busy)
                        }
                    }
                    BrowserBotPicker(server: server, model: model)
                    BrowserBoxSwitchNotes(model: model)
                }
                .padding(.top, AppleMetrics.groupSpacing)
            } else if let problem = model.problem {
                SettingBlock(title: "Browser Box") {
                    Text(problem).font(.callout).foregroundStyle(.orange)
                    Button("Retry") { Task { await model.load() } }
                }
                .padding(.top, AppleMetrics.groupSpacing)
            }
        }
        .browserBoxRootfulQuestion(model)
        .task(id: server.id) {
            guard store.launchWorkEnabled else { return }
            model.client = { [store, server] in try store.herdrClient(for: server) }
            await model.load()
        }
    }

    private func detail(_ status: HerdrClient.BrowserBoxServer) -> String {
        let what = "A private Chrome for one bot on \(server.name), the browser bot; the others hand it browser work. Watch it or take over in its Desktop tab."
        guard let runtime = status.runtimeLabel else { return what + " No container runtime was found on this server." }
        return what + " Runs on \(runtime)."
    }
}

/// Settings → Servers → Browser Box: "Browser bot", the one bot on the server that holds the browser. The main bot by
/// default; a bot whose name or mission mentions browser use is suggested, never chosen by itself. A change asks first,
/// then goes over the person's route and closes the old holder's box window.
struct BrowserBotPicker: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismissWindow) private var dismissWindow
    let server: HerdrServer
    @ObservedObject var model: BrowserBoxSwitch

    var body: some View {
        let bots = store.herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }
        if case .bot(let holder)? = model.status?.holder, !bots.isEmpty {
            let candidates = bots.map { BrowserBoxSwitch.Candidate(id: $0.id.uuidString.lowercased(), name: $0.name, mission: store.herdrMissions[$0.id]?.objective) }
            VStack(alignment: .leading, spacing: 4) {
                Picker("Browser bot", selection: Binding(get: { holder ?? "" }, set: { model.propose(bot: $0) })) {
                    if holder == nil { Text("None").tag("") }
                    ForEach(bots) { bot in
                        Text(store.createsHerdrBots(bot) ? "\(bot.name) (main bot)" : bot.name).tag(bot.id.uuidString.lowercased())
                    }
                }
                .disabled(model.busy)
                .accessibilityIdentifier("browserBox.browserBot")
                if let suggested = BrowserBoxSwitch.suggestion(among: candidates, holder: holder),
                   let bot = bots.first(where: { $0.id.uuidString.lowercased() == suggested }) {
                    Button("Suggested: \(bot.name) mentions browser use") { model.propose(bot: suggested) }
                        .buttonStyle(.link).font(.callout)
                }
                Text("Only this bot uses the browser; every other bot hands browser work to it.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            .confirmationDialog("Change the browser bot?", isPresented: Binding(get: { model.proposedBrowserBot != nil },
                                                                              set: { if !$0 { model.cancelBrowserBot() } })) {
                Button("Change") { Task { await confirm(bots: bots) } }
                Button("Cancel", role: .cancel) { model.cancelBrowserBot() }
            } message: {
                let name = bots.first { $0.id.uuidString.lowercased() == model.proposedBrowserBot }?.name ?? "this bot"
                Text("\(name) will hold the Browser Box and the other bots will hand browser work to it. The current browser bot’s Browser Box window closes.")
            }
        }
    }

    private func confirm(bots: [Bot]) async {
        guard let move = await model.confirmBrowserBot() else { return }
        store.browserBoxBots[server.id] = .bot(move.to)
        if let old = bots.first(where: { $0.id.uuidString.lowercased() == move.from }) {
            dismissWindow(value: BrowserBoxWindowRequest(server: server, bot: old.id, botName: old.name))
        }
    }
}

/// A bot's Desktop tab while the box is off on its server: "Turn on…" in place of the terminal command. The tab owns
/// the switch, so what it said stays once the tab shows the box.
struct BrowserBoxTurnOn: View {
    @ObservedObject var model: BrowserBoxSwitch

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("The Browser Box is off on this server.").font(.callout).foregroundStyle(.secondary)
            Button("Turn on…") { Task { await model.turn(on: true) } }
                .controlSize(.small)
                .disabled(model.busy)
        }
    }
}
