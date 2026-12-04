import SwiftUI

/// The server's Browser Box On/Off (`GET`/`POST /api/browser-box`), so nobody needs `swarmhub-herdr service browser
/// enable` in a terminal on the server. Settings → Servers shows it as a switch; a bot's Desktop tab offers "Turn on…"
/// while it is off. Turning on over rootful Docker asks first, then sends `allow_rootful`. A refusal stays beside the
/// control (never the app's alert).
@MainActor final class BrowserBoxSwitch: ObservableObject {
    static let olderServer = "Update this server to use Browser Box."
    static let rootfulQuestion = "Docker on this server runs as root. The box is still isolated: its Chrome can’t reach this server or your network. Turn on?"
    /// The server registers the browser tool when a bot's agent starts (`browser_box::browser_for`), so a running
    /// agent gets it with its next start; "Start fresh" (Details → Model → Advanced) starts one now.
    static let turnedOn = "The Browser Box is on. Each bot gets its browser the next time its agent starts. To give a bot its browser now, choose Start fresh in its Details, under Model → Advanced (that starts a new conversation)."
    static let turnedOff = "The Browser Box is off. Running boxes were stopped; bots keep their browser profiles for when it is on again."

    @Published private(set) var status: HerdrClient.BrowserBoxServer?
    /// The server has no switch (older than workspace server 0.2.60).
    @Published private(set) var hidden = false
    @Published private(set) var busy = false
    @Published var problem: String?
    @Published private(set) var note: String?
    @Published var confirmingRootful = false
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
        if on, status.rootful { confirmingRootful = true; return }
        await send(on: on, allowRootful: false)
    }

    func confirmRootful() async {
        confirmingRootful = false
        await send(on: true, allowRootful: true)
    }

    func cancelRootful() { confirmingRootful = false }

    private func send(on: Bool, allowRootful: Bool) async {
        busy = true
        defer { busy = false }
        do {
            status = try await client().setBrowserBox(enabled: on, allowRootful: allowRootful)
            note = on ? Self.turnedOn : Self.turnedOff
        } catch BrowserBox.Failure.notOnServer {
            hidden = true
            problem = Self.olderServer
        } catch HerdrClient.Failure.http(409, let why) where on && !allowRootful && BrowserBox.isRootfulRefusal(why) {
            // Docker turned out to run as root after all: the same question as for a status that said so.
            confirmingRootful = true
        } catch {
            problem = BrowserBox.inAppWords(error.localizedDescription)
        }
    }
}

extension View {
    /// The question before turning the box on over rootful Docker.
    func browserBoxRootfulQuestion(_ model: BrowserBoxSwitch) -> some View {
        confirmationDialog("Turn on the Browser Box?",
                           isPresented: Binding(get: { model.confirmingRootful }, set: { if !$0 { model.cancelRootful() } })) {
            Button("Turn On") { Task { await model.confirmRootful() } }
            Button("Cancel", role: .cancel) { model.cancelRootful() }
        } message: {
            Text(BrowserBoxSwitch.rootfulQuestion)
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
                    } else if let why = status.isolationProblem, status.runtime != nil {
                        Text(BrowserBox.inAppWords(why)).font(.callout).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                    }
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
        let what = "A private Chrome each bot on \(server.name) can use. Watch it or take over in a bot’s Desktop tab."
        guard let runtime = status.runtimeLabel else { return what + " No container runtime was found on this server." }
        return what + " Runs on \(runtime)."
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
