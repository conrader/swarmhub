import AppKit
import SwiftUI

// MARK: Model

/// The holder bot's browser mode and Konrad's Chrome, owned by the bot's `BrowserBoxModel` and read with the box's state
/// (`BrowserBoxModel.follow`). The pairing code lives here only while it is shown; the token never reaches the app.
@MainActor final class BrowserChromeModel: ObservableObject {
    /// A code on screen for the extension's popup.
    struct ShownCode: Equatable {
        let code: String
        let expires: Date
        let address: ChromePairing.Address
    }

    /// The extension copied out of the app, and its install steps.
    struct Installed: Equatable {
        let folder: URL
        let steps: String
    }

    /// nil: not read yet, or the server has no Chrome routes (the section is hidden).
    @Published private(set) var status: BrowserChromeStatus?
    @Published private(set) var code: ShownCode?
    @Published private(set) var installed: Installed?
    @Published private(set) var busy = false
    @Published var problem: String?
    /// The store's client for the holder's server (set by `BrowserBoxModel`).
    var client: @MainActor () throws -> HerdrClient = { throw HerdrClient.Failure.invalidURL }
    /// When the code on screen was issued: a pairing after it ends the code's display.
    private var codeIssued: Date?
    /// Copies the bundled extension out of the app; a test sets its own.
    var install: () throws -> URL = { try ChromeExtensionFolder.install() }
    /// Shows the installed folder in Finder (`NSWorkspace.activateFileViewerSelecting` through `ExternalLink`); a test sets its own.
    var reveal: @MainActor (URL) -> Void = { ExternalLink.revealInFinder($0) }
    /// The clock for remembering an older server; a test sets its own.
    var now: () -> Date = { .now }
    /// An older server (no Chrome routes) answered 404 at this address: it is not asked again until then, or until
    /// the server's address changes.
    private var olderServer: (address: URL, until: Date)?
    static let olderServerAskAgain: TimeInterval = 5 * 60

    func refresh() async {
        // A 404 (an older server) hides the section and is remembered for 5 minutes; a failed read keeps the last
        // status (the box's line reports it).
        guard let client = try? client() else { return }
        if let older = olderServer, older.address == client.baseURL, now() < older.until { return }
        do {
            let next = try await client.browserChromeStatus()
            olderServer = next == nil ? (client.baseURL, now().addingTimeInterval(Self.olderServerAskAgain)) : nil
            apply(next)
        } catch {}
    }

    private func apply(_ next: BrowserChromeStatus?) {
        status = next
        if let code, code.expires <= .now { self.code = nil }
        if let issued = codeIssued, let paired = next?.paired,
           Date(timeIntervalSince1970: TimeInterval(paired.pairedMs) / 1000) >= issued {
            code = nil; codeIssued = nil
        }
    }

    private func run(_ work: () async throws -> Void) async {
        busy = true; problem = nil
        defer { busy = false }
        do { try await work() } catch { problem = error.localizedDescription }
    }

    func setMode(_ mode: BrowserMode) async {
        guard mode != status?.mode else { return }
        await run { apply(try await client().setBrowserMode(mode)) }
    }

    func pair() async {
        await run {
            let client = try client()
            let issued = Date.now
            let answer = try await client.browserChromeCode()
            codeIssued = issued.addingTimeInterval(-1)
            code = ShownCode(code: answer.code, expires: answer.expires,
                             address: ChromePairing.serverAddress(addresses: status?.addresses ?? [], base: client.baseURL))
        }
    }

    func hideCode() { code = nil; codeIssued = nil }

    /// The person's Allow or Deny on the pairing card; the server answers the waiting extension.
    func answer(_ request: BrowserChromeStatus.PairingRequest, allow: Bool) async {
        await run {
            try await client().answerChromePairing(id: request.id, allow: allow)
            await refresh()
        }
    }

    func unpair() async {
        await run { apply(try await client().unpairChrome()) }
    }

    /// Copies the extension to Application Support, shows it in Finder and the steps from its `INSTALL.txt`.
    func installInChrome() {
        problem = nil
        do {
            let folder = try install()
            installed = Installed(folder: folder, steps: ChromeExtensionFolder.steps(in: folder) ?? "")
            reveal(folder)
        } catch {
            problem = error.localizedDescription
        }
    }

    func hideInstallSteps() { installed = nil }
}

// MARK: Section

/// Details → Desktop, on the bot that holds the browser: which browser it uses, and Konrad's Chrome. Shown only when the
/// server has the Chrome routes. The pairing card lives only here, in the app: no bot can answer it.
struct BrowserChromeSection: View {
    @ObservedObject var model: BrowserChromeModel

    var body: some View {
        if let status = model.status {
            VStack(alignment: .leading, spacing: 8) {
                Picker("Browser", selection: Binding(get: { status.mode }, set: { mode in Task { await model.setMode(mode) } })) {
                    Text("Browser Box").tag(BrowserMode.box)
                    Text("Chrome on this Mac").tag(BrowserMode.chrome)
                }
                .pickerStyle(.segmented)
                .disabled(model.busy)
                .accessibilityIdentifier("browserChrome.mode")

                if let request = status.pairingRequest { pairingCard(request) }
                if status.mode == .chrome { chrome(status) }
                if let problem = model.problem { Text(problem).font(.caption).foregroundStyle(.red) }
            }
        }
    }

    @ViewBuilder private func chrome(_ status: BrowserChromeStatus) -> some View {
        HStack(spacing: 6) {
            Image(systemName: status.connected ? (status.paused ? "pause.circle" : "checkmark.circle") : "xmark.circle")
                .foregroundStyle(status.connected && !status.paused ? Color.green : Color.secondary)
            Text(status.stateLine).font(.callout)
                .accessibilityIdentifier("browserChrome.state")
        }
        if let note = status.unpauseAsked { Text(note).font(.caption).foregroundStyle(.secondary) }
        if let paired = status.paired {
            Text("Paired with \(paired.mac).").font(.caption).foregroundStyle(.secondary)
        }
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 8) { buttons(status) }
            VStack(alignment: .leading, spacing: 6) { buttons(status) }
        }.controlSize(.small)
        if let code = model.code { codeBox(code) }
        if let installed = model.installed { installBox(installed) }
    }

    @ViewBuilder private func buttons(_ status: BrowserChromeStatus) -> some View {
        Button("Install in Chrome…") { model.installInChrome() }
            .help("Copies the SwarmHub extension to your Mac and shows it in Finder.")
        Button("Pair Chrome…") { Task { await model.pair() } }.disabled(model.busy)
        if status.paired != nil {
            Button("Unpair") { Task { await model.unpair() } }.disabled(model.busy)
                .help("Chrome stops working for the bot until you pair it again.")
        }
    }

    private func pairingCard(_ request: BrowserChromeStatus.PairingRequest) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(request.question).font(.callout.weight(.semibold))
                .accessibilityIdentifier("browserChrome.pairingQuestion")
            Text("Allow only if you just entered the code in Chrome yourself.").font(.caption).foregroundStyle(.secondary)
            HStack(spacing: 8) {
                Button("Allow") { Task { await model.answer(request, allow: true) } }.keyboardShortcut(.defaultAction)
                Button("Deny", role: .destructive) { Task { await model.answer(request, allow: false) } }
            }.controlSize(.small).disabled(model.busy)
        }
        .padding(8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 6).fill(Color.accentColor.opacity(0.08)))
        .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color.accentColor.opacity(0.5)))
    }

    private func codeBox(_ code: BrowserChromeModel.ShownCode) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("In Chrome, click the SwarmHub icon and enter:").font(.caption).foregroundStyle(.secondary)
            switch code.address {
            case .address(let address):
                LabeledContent("Server") { Text(address).textSelection(.enabled) }.font(.callout)
            case .noHTTPS:
                Text(code.address.text).font(.caption).foregroundStyle(.orange)
            }
            LabeledContent("Code") {
                Text(code.code).font(.system(.title3, design: .monospaced)).textSelection(.enabled)
                    .accessibilityIdentifier("browserChrome.code")
            }
            HStack(spacing: 4) {
                Text("Works once, until").font(.caption).foregroundStyle(.secondary)
                Text(code.expires, style: .time).font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button("Hide") { model.hideCode() }.buttonStyle(.link).font(.caption)
            }
        }
        .padding(8)
        .background(RoundedRectangle(cornerRadius: 6).fill(AppColor.separator.opacity(0.2)))
    }

    private func installBox(_ installed: BrowserChromeModel.Installed) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("The extension is in \(installed.folder.path).").font(.caption).foregroundStyle(.secondary)
                .textSelection(.enabled)
            if !installed.steps.isEmpty { Text(installed.steps).font(.caption).textSelection(.enabled) }
            HStack {
                Button("Show in Finder") { model.reveal(installed.folder) }
                Spacer()
                Button("Hide") { model.hideInstallSteps() }.buttonStyle(.link)
            }.controlSize(.small)
        }
        .padding(8)
        .background(RoundedRectangle(cornerRadius: 6).fill(AppColor.separator.opacity(0.2)))
    }
}
