import AppKit
import SwiftUI
import UniformTypeIdentifiers
import WebKit

// MARK: Screen

/// The box's screen in a web view inside the app: a bundled page (`Resources/BrowserBox/viewer.html`) with the bundled
/// noVNC, loaded at the origin of the app's connection to the server so that the screen's WebSocket carries a matching
/// Host and Origin. The page only ever receives a single-use ticket path; it fetches nothing else from the server.
@MainActor final class BrowserBoxViewer: NSObject, ObservableObject, WKNavigationDelegate {
    enum Link: Equatable {
        case idle, opening(control: Bool), watching, controlling
        case ended(String?)
    }

    @Published private(set) var link = Link.idle
    let webView: WKWebView
    private var base: URL?
    private var ready = false
    private var expectingLoad = false
    private var pending: (path: String, control: Bool)?
    private let page: String?

    override init() {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        let module = BrowserBox.resource("novnc.js").flatMap { try? String(contentsOf: $0, encoding: .utf8) }
        if let script = module.flatMap(BrowserBox.classicScript(fromModule:)) {
            configuration.userContentController.addUserScript(WKUserScript(source: script, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        }
        page = BrowserBox.resource("viewer.html").flatMap { try? String(contentsOf: $0, encoding: .utf8) }
        webView = WKWebView(frame: .zero, configuration: configuration)
        super.init()
        configuration.userContentController.add(Messages(self), name: "box")
        webView.navigationDelegate = self
        webView.setValue(false, forKey: "drawsBackground")
    }

    /// Opens the screen through `path` on the connection at `connection` (the page is reloaded when that changed).
    func show(path: String, control: Bool, connection: URL) {
        guard let page else { link = .ended("The screen viewer is missing from this app."); return }
        link = .opening(control: control)
        pending = (path, control)
        if base != connection || !ready {
            base = connection; ready = false; expectingLoad = true
            webView.loadHTMLString(page, baseURL: connection)
        } else {
            flush()
        }
    }

    func opening(control: Bool) { link = .opening(control: control) }
    func failed(_ message: String) { link = .ended(message) }

    func disconnect() {
        pending = nil
        if ready { webView.evaluateJavaScript("window.swarmBox && window.swarmBox.disconnect()") }
        link = .idle
    }

    private func flush() {
        guard ready, let (path, control) = pending,
              let arguments = try? JSONSerialization.data(withJSONObject: [path, control]),
              let list = String(data: arguments, encoding: .utf8) else { return }
        pending = nil
        webView.evaluateJavaScript("window.swarmBox.connect.apply(null, \(list))")
    }

    fileprivate func received(_ body: Any) {
        guard let message = body as? [String: Any], let event = message["event"] as? String else { return }
        switch event {
        case "ready": ready = true; flush()
        case "connect": link = (message["control"] as? Bool) == true ? .controlling : .watching
        case "disconnect": if link != .idle { link = .ended(nil) }
        case "error": link = .ended(message["detail"] as? String)
        default: break
        }
    }

    // Only the bundled page itself loads here; links and redirects never navigate the viewer.
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        guard expectingLoad, action.targetFrame?.isMainFrame == true, action.navigationType == .other else { return .cancel }
        expectingLoad = false
        return .allow
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        ready = false; base = nil
        link = .ended("The screen viewer stopped.")
    }

    /// The content controller keeps its handlers; this one holds the viewer weakly.
    private final class Messages: NSObject, WKScriptMessageHandler {
        weak var viewer: BrowserBoxViewer?
        init(_ viewer: BrowserBoxViewer) { self.viewer = viewer }
        func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
            let body = message.body
            MainActor.assumeIsolated { viewer?.received(body) }
        }
    }
}

struct BrowserBoxScreen: NSViewRepresentable {
    let viewer: BrowserBoxViewer
    func makeNSView(context: Context) -> WKWebView { viewer.webView }
    func updateNSView(_ view: WKWebView, context: Context) {}
}

// MARK: Model

/// One bot's box as a panel or window shows it: its state (read every 3 s while shown) and the screen connection.
@MainActor final class BrowserBoxModel: ObservableObject {
    @Published private(set) var state: BrowserBoxState?
    @Published private(set) var busy: String?
    @Published var problem: String?
    /// Whether the screen can open on this connection (`BrowserBox.screenReachable`); read with each state.
    @Published private(set) var screenReachable = true
    let viewer = BrowserBoxViewer()
    let bot: UUID
    /// The store's client for the box's server, set once the view is mounted.
    var client: @MainActor () throws -> HerdrClient = { throw HerdrClient.Failure.invalidURL }
    private var watchedOnce = false
    /// The Desktop tab while the bot's own window shows the screen: the tab does not connect (the screen takes one
    /// connection; the window has it).
    @Published private(set) var inWindow = false
    /// "Jarvis took the browser back.": the bot ended the person's take-over (`desktop::take_back` on the server).
    @Published private(set) var note: String?

    init(bot: UUID) { self.bot = bot }

    func setInWindow(_ shown: Bool) {
        guard shown != inWindow else { return }
        inWindow = shown
        if shown { viewer.disconnect() } else { watchedOnce = false; Task { await refresh() } }
    }

    func refresh() async {
        do {
            let client = try client()
            screenReachable = BrowserBox.screenReachable(client.baseURL)
            let (next, said) = try await client.browserBoxStatus(bot: bot)
            state = next
            problem = nil
            if let said, said != note {
                note = said
                // The bot took the browser back: the person goes on watching.
                if case .ended = viewer.link, !inWindow { watchedOnce = false; viewer.disconnect() }
            }
            if next == .running, !watchedOnce, !inWindow, viewer.link == .idle, screenReachable { await open(control: false) }
            if next != .running, next != .starting, [.watching, .controlling].contains(viewer.link) { viewer.disconnect() }
        } catch {
            problem = error.localizedDescription
        }
    }

    /// Polls while the caller's task lives.
    func follow() async {
        while !Task.isCancelled {
            await refresh()
            try? await Task.sleep(for: .seconds(3))
        }
    }

    /// Watching (`control` false) or taking over: a fresh single-use ticket, then the page reconnects with it. Asking for
    /// a ticket starts a stopped box.
    func open(control: Bool) async {
        watchedOnce = true
        problem = nil
        if control { note = nil }
        viewer.opening(control: control)
        do {
            let client = try client()
            let path = try await client.browserBoxTicket(bot: bot, control: control)
            guard BrowserBox.screenReachable(client.baseURL) else {
                viewer.failed("The screen is shown only when this server is on this Mac or reached over SSH.")
                return
            }
            viewer.show(path: path, control: control, connection: try await client.connectedBaseURL())
        } catch {
            viewer.failed(error.localizedDescription)
        }
        await refreshQuietly()
    }

    func stop() async {
        viewer.disconnect()
        busy = "Stopping…"
        defer { busy = nil }
        do { state = try await client().stopBrowserBox(bot: bot) } catch { problem = error.localizedDescription }
    }

    private func refreshQuietly() async {
        if let next = try? await client().browserBoxState(bot: bot) { state = next }
    }

    func importPasswords(_ rows: [ChromePasswordExport.Row]) async throws -> Int {
        viewer.disconnect()
        defer { Task { await refreshQuietly() } }
        return try await client().importBrowserPasswords(bot: bot, logins: rows)
    }
}

// MARK: Desktop tab and window

/// One window per bot: SwiftUI brings an open window with an equal value to the front instead of opening another, so
/// equality is the bot on its server only (a second window would take the screen's one connection from the first).
struct BrowserBoxWindowRequest: Identifiable, Hashable, Codable {
    let server: HerdrServer
    let bot: UUID
    let botName: String
    var id: String { "\(server.id)/\(bot.uuidString)" }

    static func == (a: Self, b: Self) -> Bool { a.id == b.id }
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
}

/// Details → Desktop.
struct BrowserBoxPanel: View {
    let bot: Bot
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let server = store.herdrServer(for: bot)
        BrowserBoxContent(bot: bot.id, botName: bot.name, server: server, compact: true) {
            openWindow(value: BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name))
        }
        .id("\(bot.id)-\(server.id)-\(server.place)-\(server.address)")
    }
}

/// The box in its own window.
struct BrowserBoxWindow: View {
    let request: BrowserBoxWindowRequest
    @EnvironmentObject private var store: AppStore
    var body: some View {
        BrowserBoxContent(bot: request.bot, botName: request.botName, server: request.server, compact: false, openWindow: nil)
            .onAppear { store.browserBoxWindows.insert(request.bot) }
            .onDisappear { store.browserBoxWindows.remove(request.bot) }
            .padding(12)
            .navigationTitle("\(request.botName) · Browser Box")
            .frame(minWidth: 640, minHeight: 480)
    }
}

struct BrowserBoxContent: View {
    let bot: UUID
    let botName: String
    let server: HerdrServer
    let compact: Bool
    let openWindow: (() -> Void)?
    @EnvironmentObject private var store: AppStore
    @StateObject private var model: BrowserBoxModel
    /// The server's On/Off, offered while the box is off there.
    @StateObject private var serverSwitch = BrowserBoxSwitch()
    @State private var importing: PasswordImport?
    @State private var importProblem: String?

    init(bot: UUID, botName: String, server: HerdrServer, compact: Bool, openWindow: (() -> Void)?) {
        self.bot = bot; self.botName = botName; self.server = server; self.compact = compact; self.openWindow = openWindow
        _model = StateObject(wrappedValue: BrowserBoxModel(bot: bot))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            header
            if model.state == .off {
                BrowserBoxTurnOn(model: serverSwitch)
            } else if let state = model.state, state == .unavailable || state == .unknownBot {
                Text(state.label).font(.callout).foregroundStyle(.secondary)
            } else {
                controls
                screen
            }
            BrowserBoxSwitchNotes(model: serverSwitch)
            if let problem = model.problem { Text(problem).font(.caption).foregroundStyle(.red) }
        }
        .browserBoxRootfulQuestion(serverSwitch)
        // Read the bot's box at once when the server's box was just turned on, instead of at the next poll.
        .onChange(of: serverSwitch.status?.enabled) { _, on in if on == true { Task { await model.refresh() } } }
        .task {
            model.client = { [store, server] in try store.herdrClient(for: server) }
            serverSwitch.client = model.client
            await model.follow()
        }
        .onChange(of: compact && store.browserBoxWindows.contains(bot), initial: true) { _, shown in model.setInWindow(shown) }
        .onDisappear { model.viewer.disconnect() }
        .sheet(item: $importing) { job in
            PasswordImportSheet(job: job, botName: botName, model: model) { importing = nil }
        }
    }

    private var header: some View {
        HStack {
            Label("Browser Box", systemImage: "macwindow").font(.headline)
            Spacer()
            Text(model.state?.label ?? "Checking…").font(.caption).foregroundStyle(.secondary)
                .accessibilityIdentifier("browserBox.state")
        }
    }

    @ViewBuilder private var controls: some View {
        let state = model.state
        let link = model.viewer.link
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 8) { buttons(state: state, link: link) }
            VStack(alignment: .leading, spacing: 6) { buttons(state: state, link: link) }
        }.controlSize(.small)
        if !model.screenReachable {
            Text("The screen is shown only when this server is on this Mac or reached over SSH. Start, Stop and passwords still work.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    @ViewBuilder private func buttons(state: BrowserBoxState?, link: BrowserBoxViewer.Link) -> some View {
        let opening = if case .opening = link { true } else { false }
        if state == .stopped || state == .stopping {
            Button("Start") { Task { await model.open(control: false) } }.disabled(opening || state == .stopping)
        }
        if model.screenReachable, !model.inWindow, state == .running || state == .starting {
            switch link {
            case .controlling:
                Button("Return to watching") { Task { await model.open(control: false) } }
            case .watching:
                Button("Take over") { Task { await model.open(control: true) } }
                    .help("Use the box’s keyboard and mouse, for example to solve a captcha. The bot’s browser waits until you return.")
            case .idle, .ended:
                Button("Watch") { Task { await model.open(control: false) } }
            case .opening:
                EmptyView()
            }
        }
        if state == .running || state == .starting {
            Button("Stop") { Task { await model.stop() } }.disabled(model.busy != nil)
        }
        Button("Import passwords from Chrome export…") { choosePasswordsFile() }
            .disabled(state == nil || model.busy != nil)
        if let openWindow { Button("Open Browser Box", systemImage: "arrow.up.forward.app") { openWindow() } }
    }

    @ViewBuilder private var screen: some View {
        let link = model.viewer.link
        if let note = model.note { Text(note).font(.caption).foregroundStyle(.secondary) }
        if model.inWindow {
            HStack {
                Text("Shown in its window.").font(.callout).foregroundStyle(.secondary)
                if let openWindow { Button("Open in its window") { openWindow() }.controlSize(.small) }
            }
        } else {
        VStack(alignment: .leading, spacing: 4) {
            switch link {
            case .opening(let control):
                ProgressView(control ? "Taking over…" : (model.state == .running ? "Opening the screen…" : "Starting the box…")).controlSize(.small)
            case .watching: Text("Watching. Take over when the bot needs you, for example for a captcha.").font(.caption).foregroundStyle(.secondary)
            case .controlling: Text("You have control. The bot’s browser waits until you return to watching.").font(.caption).foregroundStyle(.secondary)
            case .ended(let why): Text(why ?? "The screen connection ended.").font(.caption).foregroundStyle(.secondary)
            case .idle: EmptyView()
            }
            if model.screenReachable {
                BrowserBoxScreen(viewer: model.viewer)
                    .aspectRatio(1280.0 / 800.0, contentMode: .fit)
                    .frame(maxWidth: .infinity, minHeight: compact ? 160 : 300)
                    .clipShape(RoundedRectangle(cornerRadius: 6))
                    .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(link == .controlling ? Color.accentColor : AppColor.separator, lineWidth: link == .controlling ? 2 : 1) }
                    .accessibilityLabel("Browser Box screen")
            }
            if let importProblem { Text(importProblem).font(.caption).foregroundStyle(.red) }
        }
        }
    }

    /// Reads the export into memory only; the file itself stays where the person saved it.
    private func choosePasswordsFile() {
        importProblem = nil
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.commaSeparatedText, .plainText]
        panel.allowsMultipleSelection = false
        panel.message = "Choose the passwords file you exported from Chrome (Passwords → Settings → Export passwords)."
        panel.prompt = "Choose"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            let size = (try url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            guard size <= 20 * 1024 * 1024 else { throw ChromePasswordExport.Failure.notChromeExport }
            let rows = try ChromePasswordExport.parse(try Data(contentsOf: url))
            guard !rows.isEmpty else { throw ChromePasswordExport.Failure.noPasswords }
            importing = PasswordImport(file: url, rows: rows)
        } catch {
            importProblem = error.localizedDescription
        }
    }
}

// MARK: Passwords from a Chrome export

/// The parsed export while the sheet is open; dropped with the sheet.
final class PasswordImport: Identifiable {
    let id = UUID()
    let file: URL
    let rows: [ChromePasswordExport.Row]
    let sites: [ChromePasswordExport.Site]
    init(file: URL, rows: [ChromePasswordExport.Row]) {
        self.file = file; self.rows = rows; sites = ChromePasswordExport.sites(rows)
    }
}

struct PasswordImportSheet: View {
    let job: PasswordImport
    let botName: String
    @ObservedObject var model: BrowserBoxModel
    let close: () -> Void
    @State private var ticked: Set<String> = []
    @State private var search = ""
    @State private var confirming = false
    @State private var running = false
    @State private var imported: Int?
    @State private var failure: String?
    @State private var trashed = false

    private var shown: [ChromePasswordExport.Site] {
        let query = search.trimmingCharacters(in: .whitespaces).lowercased()
        return query.isEmpty ? job.sites : job.sites.filter { $0.searchText.contains(query) }
    }
    private var chosenRows: [ChromePasswordExport.Row] { ChromePasswordExport.sendable(ChromePasswordExport.rows(job.rows, inSites: ticked)) }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Import passwords into \(botName)’s browser").font(.headline)
            if let imported { done(imported) } else { picker }
        }
        .padding(18)
        .frame(width: 520, height: 520)
    }

    @ViewBuilder private var picker: some View {
        Label("The bot will be signed in to these sites and can read what its browser shows. The box stops while the passwords are written.",
              systemImage: "exclamationmark.triangle")
            .font(.callout).fixedSize(horizontal: false, vertical: true)
        HStack {
            TextField("Search sites", text: $search).textFieldStyle(.roundedBorder)
            Button("Select shown") { ticked.formUnion(shown.map(\.host)) }.disabled(running)
            Button("None") { ticked = [] }.disabled(running)
        }.controlSize(.small)
        List(shown) { site in
            Toggle(isOn: Binding(get: { ticked.contains(site.host) }, set: { on in if on { ticked.insert(site.host) } else { ticked.remove(site.host) } })) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(site.host)
                    Text(site.usernames.joined(separator: ", ")).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }.disabled(running)
        }
        .listStyle(.bordered)
        if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
        HStack {
            if running {
                ProgressView().controlSize(.small)
                Text("Writing passwords into the box… This can take a few minutes.").font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Button("Cancel", role: .cancel) { close() }.keyboardShortcut(.cancelAction).disabled(running)
            Button("Import \(ticked.count) \(ticked.count == 1 ? "site" : "sites")…") { confirming = true }
                .keyboardShortcut(.defaultAction).disabled(ticked.isEmpty || running || chosenRows.isEmpty)
        }
        .confirmationDialog("Import passwords for \(ticked.count) \(ticked.count == 1 ? "site" : "sites")?", isPresented: $confirming) {
            Button("Import") { send() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The bot will be signed in to these sites and can read what its browser shows. The box stops while the passwords are written.")
        }
    }

    private func done(_ count: Int) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Imported \(count) \(count == 1 ? "password" : "passwords").").font(.title3)
            Text("Delete the exported CSV file now — it holds your passwords in plain text.").fixedSize(horizontal: false, vertical: true)
            if trashed { Text("Moved to the Trash. Empty the Trash to delete it for good.").font(.caption).foregroundStyle(.secondary) }
            if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
            Spacer()
            HStack {
                Spacer()
                Button("Move CSV to Trash") {
                    do { try FileManager.default.trashItem(at: job.file, resultingItemURL: nil); trashed = true; failure = nil }
                    catch { failure = "Could not move the file to the Trash. Delete it in Finder." }
                }.disabled(trashed)
                Button("Done") { close() }.keyboardShortcut(.defaultAction)
            }
        }
    }

    private func send() {
        let rows = chosenRows
        running = true; failure = nil
        Task {
            defer { running = false }
            do { imported = try await model.importPasswords(rows) }
            catch { failure = error.localizedDescription }
        }
    }
}
