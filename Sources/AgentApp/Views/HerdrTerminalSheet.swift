import SwiftUI
import WebKit

struct HerdrPickerTarget: Identifiable {
    let id = UUID()
    let record: HerdrModelConfirmation
    let agent: HerdrClient.AgentRef
    let program: String
}

struct HerdrTerminalTarget: Identifiable {
    let agent: HerdrClient.AgentRef
    var title: String? = nil
    var id: HerdrClient.AgentRef { agent }
}

/// One exact terminal of a bot, for a sheet that is not opened from the bot's own chat.
struct BotTerminalTarget: Identifiable, Equatable {
    let bot: Bot
    let agent: HerdrClient.AgentRef
    var id: HerdrClient.AgentRef { agent }
}

struct HerdrTerminalSheet: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let bot: Bot
    let agent: HerdrClient.AgentRef
    var title: String? = nil
    var group: GroupChat? = nil
    var target: HerdrPickerTarget? = nil
    var didConfirm: (() -> Void)? = nil
    @State private var terminal: (url: URL, token: String)?
    /// Set when the session runs without a terminal: its activity is shown, and nothing is attached.
    @State private var structured: StructuredSession?
    @State private var error: String?

    var body: some View {
        let heading = title ?? bot.name
        TerminalSheetLayout(heading: heading) {
            if structured == nil, store.herdrPrompt(for: bot, in: group)?.agent == agent,
               let fallback = store.herdrPromptAnswer(for: bot, in: group) {
                Button(fallback.button) {
                    if !store.answerHerdrPrompt(for: bot, in: group) { error = "The external terminal could not be opened." }
                }.help(fallback.help)
            }
            Button("Done") { dismiss() }
        } content: {
            if let target {
                Text(target.program == "Claude Code" ? "Switching this conversation to \(target.record.label). If the picker does not open, type /model. Highlight the model and press the session-only shortcut." : "Choose \(target.record.label) in the running agent’s /model picker and confirm its options.")
                    .font(.callout)
            }
            if let error { Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled) }
            if let structured {
                StructuredSessionActivity(server: store.herdrServer(for: bot), session: structured)
            } else if let terminal {
                TerminalSurface(url: terminal.url, token: terminal.token, agent: agent, name: heading, target: target, confirmed: {
                    guard let target else { return }
                    store.rememberModel(target.record, for: bot)
                    didConfirm?()
                    dismiss()
                }, failed: { error = $0 })
            } else if error == nil { ProgressView("Connecting…") }
        }
        .task {
            do {
                let server = store.herdrServer(for: bot)
                let connection = try store.herdrClient(for: server)
                if let target {
                    let workspace = try await connection.workspace()
                    let current = connection.liveAgent(named: bot.herdrAgentName, in: workspace)
                    if let current, !current.hasTerminal {
                        try Task.checkCancellation()
                        // The picker was opened on an older reading. The next message renews the session, as the note says.
                        store.markModelSwitch(bot)
                        throw BackendError.unavailable(HerdrAgentControls.renewNote(model: target.record.label))
                    }
                    guard target.record.matches(server: server.id, core: workspace.core, agent: current?.ref),
                          workspace.templates.first(where: { $0.name == current?.template })?.modelAgent == target.program,
                          current?.status?.state != "working", current?.status?.state != "blocked" else {
                        throw BackendError.unavailable("The session changed or is busy. Try the model switch when it is ready.")
                    }
                } else {
                    // Read now, not from the cache: a session without a terminal must never get one attached.
                    let workspace = try await connection.workspace()
                    try Task.checkCancellation()
                    if let session = workspace.agents.first(where: { $0.ref == agent }), !session.hasTerminal {
                        structured = StructuredSession(agent: session, core: workspace.core)
                        return
                    }
                }
                let url = try await connection.connectedBaseURL().appendingPathComponent("chat-terminal")
                try Task.checkCancellation()
                terminal = (url, connection.token)
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

/// An AI program signing in on its server. The server reads the sign-in page and, where the program shows one, the
/// one-time code from the program's own screen; here they are a button and a code to copy. A code the page shows is
/// typed into the program through the same terminal the sheet always had. That terminal stays behind "Show details",
/// for a sign-in the server cannot read. The sheet closes when the program's login ends well. A login that ends with
/// an error, or that the server stops answering about, keeps it open with the reason and a button that tries again.
///
/// A code is a key to an account: it is only held in this view, is emptied when it is sent, and goes into no log,
/// setting or error text.
struct AISignInSheet: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let server: HerdrServer
    /// The access key, for a server the setup wizard has not saved yet; nil: the saved one.
    var key: String? = nil
    let start: HerdrClient.SignInStart
    /// The program's login ended (not when the sheet is closed before it does).
    let finished: () -> Void
    /// A render passes a state in; nothing connects then.
    var preview: HerdrClient.SignInStatus?
    @State private var terminal: (url: URL, token: String)?
    @State private var input = TerminalInput()
    @State private var status: HerdrClient.SignInStatus?
    @State private var entered = ""
    @State private var sending = false
    /// Seconds since the code was sent; nil while there is none on its way.
    @State private var waited: Int?
    @State private var unread = false
    @State private var copied = false
    @State private var showDetails = false
    @State private var error: String?
    /// The sign-in that "Try again" started, in place of `start`.
    @State private var restarted: HerdrClient.SignInStart?
    @State private var attempt = 0
    @State private var stopped = false
    @State private var restarting = false
    /// Signing in through this Mac's browser failed: the next attempt shows a code instead.
    @State private var codeOnly = false

    private var running: HerdrClient.SignInStart { restarted ?? start }

    /// How long the program may take before the sheet says that there is nothing to read, or that a code did not work.
    private static let patience = (reading: 10, code: 20)
    private var shown: HerdrClient.SignInStatus? { preview ?? status }

    var body: some View {
        AppFrame(title: L10n.tr("Sign in to %@", start.program)) { EmptyView() } content: {
            ScrollView(.vertical) {
                VStack(alignment: .leading, spacing: FrameMetrics.sectionSpacing) {
                    if !stopped { guide }
                    if let error { FrameNotice(tone: .caution, text: error) }
                    if stopped { retry }
                    Button(showDetails ? L10n.tr("Hide details") : L10n.tr("Show details")) { showDetails.toggle() }
                        .buttonStyle(.plain).foregroundStyle(.tint).accessibilityIdentifier("signIn.details")
                    if let terminal {
                        // It keeps its size while it is hidden: a smaller one would wrap the page's address on the
                        // program's screen, where the server reads it.
                        TerminalSurface(url: terminal.url, token: terminal.token, agent: running.agent, name: start.program,
                                        target: nil, confirmed: {}, failed: { if !stopped { error = $0 } }, input: input)
                            .id(running.agent)
                            .frame(height: 340)
                            .frame(height: showDetails ? 340 : 0, alignment: .top).clipped()
                            .opacity(showDetails ? 1 : 0).allowsHitTesting(showDetails).accessibilityHidden(!showDetails)
                    }
                }
                .padding(FrameMetrics.contentPadding).frame(maxWidth: .infinity, alignment: .leading)
            }.scrollBounceBehavior(.basedOnSize)
        }
        .environment(\.framePresentation, .sheet).environment(\.frameClose, nil)
        .task(id: attempt) { if preview == nil { await follow() } }
        .onDisappear { entered = "" }
    }

    private var retry: some View {
        HStack(spacing: FrameMetrics.controlSpacing) {
            Button(L10n.tr("Try again"), action: again)
                .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                .disabled(restarting).accessibilityIdentifier("signIn.retry")
            if restarting { ProgressView().controlSize(.small) }
        }
    }

    @ViewBuilder private var guide: some View {
        if let page = shown?.page {
            VStack(alignment: .leading, spacing: 12) {
                Text(AISignInSheet.hint(code: shown?.code != nil, browser: shown?.browser == true)).fixedSize(horizontal: false, vertical: true)
                if let code = shown?.code {
                    HStack(spacing: FrameMetrics.controlSpacing) {
                        Text(code).font(.title2.monospaced().weight(.semibold)).textSelection(.enabled)
                        Button(copied ? L10n.tr("Copied") : L10n.tr("Copy code")) {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(code, forType: .string)
                            copied = true
                        }.buttonStyle(.appleSecondary)
                    }
                }
                Button(L10n.tr("Open page")) { ExternalLink.open(page) }
                    .buttonStyle(.appleProminent).keyboardShortcut(entered.isEmpty ? .defaultAction : nil)
                    .help(page.host ?? "").accessibilityIdentifier("signIn.open")
                if shown?.code == nil, shown?.browser != true { codeField }
            }
        } else if unread {
            FrameNotice(tone: .info, text: L10n.tr("%@ could not read this sign-in. Choose Show details and follow it there.", AppConstants.name))
        } else {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text(L10n.tr("Getting the sign-in page…")).foregroundStyle(.secondary)
            }
        }
    }

    private var codeField: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: FrameMetrics.controlSpacing) {
                SecureField(L10n.tr("Code from the page"), text: $entered)
                    .textFieldStyle(.roundedBorder).onSubmit(send).accessibilityIdentifier("signIn.code")
                Button(L10n.tr("Continue"), action: send).buttonStyle(.appleSecondary)
                    .disabled(entered.isEmpty || sending || terminal == nil)
            }
            if sending || waited != nil {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L10n.tr("Checking the code…")).font(.callout).foregroundStyle(.secondary)
                }
            }
        }
    }

    /// What may be typed into the program: one line of printable characters, so a pasted text cannot press keys in it.
    nonisolated static func code(from text: String) -> String? {
        let code = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard (1...4096).contains(code.utf8.count), code.utf8.allSatisfy({ (0x21...0x7E).contains($0) }) else { return nil }
        return code
    }

    private func send() {
        guard !sending, !entered.isEmpty else { return }
        guard let code = Self.code(from: entered) else {
            error = L10n.tr("That does not look like a sign-in code. Copy it from the page again.")
            return
        }
        entered = ""; error = nil; sending = true
        Task {
            let accepted = await input.enter(code)
            sending = false
            if accepted { waited = 0 } else { error = L10n.tr("The code could not be passed on. Choose Show details and paste it there.") }
        }
    }

    enum Ending: Equatable { case running, done, failed }

    /// An older server says only that the login ended; the AI's account is read after that either way.
    nonisolated static func ending(_ status: HerdrClient.SignInStatus) -> Ending {
        if status.live { return .running }
        return status.failed == true ? .failed : .done
    }

    /// Keeps the sheet open with `reason`, and offers another attempt.
    private func stop(_ reason: String) {
        error = reason
        waited = nil; sending = false; stopped = true
        AccessibilityNotification.Announcement(reason).post()
    }

    /// Starts the same sign-in again. The server answers with the running one when only the connection was lost.
    private func again() {
        guard stopped, !restarting else { return }
        guard let template = running.template else {
            // An older server does not say which AI this was: look at the same sign-in again.
            error = nil; stopped = false; attempt += 1
            return
        }
        restarting = true
        Task {
            defer { restarting = false }
            do {
                let client = try store.herdrClient(for: server, token: key)
                restarted = try await client.startSignIn(template: template, localBrowser: server.kind == .local && !codeOnly)
                terminal = nil; status = nil; entered = ""; copied = false; unread = false
                error = nil; stopped = false; attempt += 1
            } catch { self.error = error.localizedDescription }
        }
    }

    private func follow() async {
        do {
            let client = try store.herdrClient(for: server, token: key)
            terminal = (try await client.connectedBaseURL().appendingPathComponent("chat-terminal"), client.token)
            var reads = 0
            while !Task.isCancelled {
                let next = try await client.signInStatus(running.agent)
                try Task.checkCancellation()
                switch Self.ending(next) {
                case .running: break
                case .done:
                    finished()
                    dismiss()
                    return
                case .failed:
                    if status?.browser == true { codeOnly = true }
                    stop(L10n.tr("The sign-in did not finish. Try again, or choose Show details to see what the AI says."))
                    return
                }
                // Keep the link once found: the terminal may scroll it away while the person signs in.
                status = .init(live: true, url: next.url ?? status?.url, code: next.code ?? status?.code, browser: next.browser)
                reads += 1
                unread = status?.page == nil && reads >= Self.patience.reading
                if let seconds = waited {
                    waited = seconds < Self.patience.code ? seconds + 1 : nil
                    if waited == nil { error = L10n.tr("The sign-in is not finished yet. Try the code again, or choose Show details to see what the AI says.") }
                }
                try await Task.sleep(for: .seconds(1))
            }
        } catch { if !Task.isCancelled { stop(error.localizedDescription) } }
    }

    nonisolated static func hint(code: Bool, browser: Bool = false) -> String {
        if browser { return L10n.tr("The sign-in page opens in your browser. Finish there and this window closes by itself. If no page opened, choose Open page.") }
        return code ? L10n.tr("Open the page on any device, sign in, and enter this code there.")
             : L10n.tr("Open the page and sign in. If it shows a code, paste it here.")
    }
}

/// Types one line into the program a `TerminalSurface` shows, as its keyboard would.
@MainActor final class TerminalInput {
    fileprivate weak var view: WKWebView?

    /// False when the terminal is not connected. The code is passed as an argument, never as part of a script.
    func enter(_ line: String) async -> Bool {
        guard let view else { return false }
        let sent = try? await view.callAsyncJavaScript("""
            const terminal = window.chatModelTerminal;
            for (let i = 0; i < 50 && terminal && !terminal.ready() && !terminal.closed(); i++) await new Promise(done => setTimeout(done, 100));
            if (!terminal || !terminal.ready() || terminal.closed()) return false;
            terminal.key(line);
            await new Promise(done => setTimeout(done, 200));
            terminal.key("\\r");
            return true;
            """, arguments: ["line": line], in: nil, contentWorld: .page)
        return sent as? Bool == true
    }
}

struct TerminalSheetLayout<Controls: View, Content: View>: View {
    let heading: String
    @ViewBuilder var controls: () -> Controls
    @ViewBuilder var content: () -> Content

    var body: some View {
        VStack(alignment: .leading) {
            HStack {
                Text(heading).font(.headline)
                Spacer()
                controls()
            }
            content()
        }
        .padding()
        .frame(minWidth: 560, idealWidth: 740, minHeight: 200, idealHeight: 490, maxHeight: .infinity)
    }
}

private struct TerminalSurface: NSViewRepresentable {
    let url: URL
    let token: String
    let agent: HerdrClient.AgentRef
    let name: String
    let target: HerdrPickerTarget?
    let confirmed: () -> Void
    let failed: (String) -> Void
    /// Set where the sheet types for the person; the sheet then also keeps its own size.
    var input: TerminalInput?

    func makeCoordinator() -> Coordinator { Coordinator(self) }
    func makeNSView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        let view = WKWebView(frame: .zero, configuration: config)
        view.navigationDelegate = context.coordinator
        view.load(URLRequest(url: url))
        return view
    }
    func updateNSView(_ view: WKWebView, context: Context) {}
    static func dismantleNSView(_ view: WKWebView, coordinator: Coordinator) {
        coordinator.attached = false
        view.navigationDelegate = nil
        view.stopLoading()
        view.loadHTMLString("", baseURL: nil)
    }

    @MainActor final class Coordinator: NSObject, WKNavigationDelegate {
        var attached = true
        var sized = false
        let terminal: TerminalSurface
        init(_ terminal: TerminalSurface) { self.terminal = terminal }

        func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
            action.targetFrame?.isMainFrame == true && action.request.url == terminal.url ? .allow : .cancel
        }

        func webView(_ view: WKWebView, didFinish navigation: WKNavigation!) {
            guard view.url == terminal.url else { return }
            terminal.input?.view = view
            view.callAsyncJavaScript("""
                window.openChatTerminal(address, created, name, token);
                await document.fonts.ready;
                await new Promise(requestAnimationFrame);
                return window.chatModelTerminal.heightForRows?.(24);
                """,
                                     arguments: ["address": terminal.agent.address, "created": String(terminal.agent.createdMs),
                                                 "name": terminal.name, "token": terminal.token], in: nil, in: .page) { result in
                guard self.attached else { return }
                if case .success(let value) = result, let height = value as? NSNumber, !self.sized, self.terminal.input == nil,
                   let window = view.window, !window.inLiveResize {
                    self.sized = true
                    TerminalSheetSize.fit(window, webView: view, viewportHeight: height.doubleValue)
                }
                if case .success = result, let target = self.terminal.target {
                    view.callAsyncJavaScript("return await window.chooseChatModel(program, id, label)", arguments: ["program": target.program, "id": target.record.id, "label": target.record.label], in: nil, in: .page) { response in
                        guard self.attached else { return }
                        if case .failure = response { self.terminal.failed("The provider has not confirmed the switch. Type /model in this terminal to check or choose the model.") }
                        if case .success(let confirmed) = response, confirmed as? Bool == true { self.terminal.confirmed() }
                    }
                }
                if case .failure = result { self.terminal.failed("This server could not open the chat terminal. Update the workspace or use the external terminal option.") }
            }
        }

        func webView(_ view: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) { terminal.failed(error.localizedDescription) }
        func webView(_ view: WKWebView, didFail navigation: WKNavigation!, withError error: Error) { terminal.failed(error.localizedDescription) }
    }
}

@MainActor enum TerminalSheetSize {
    static func fit(_ sheet: NSWindow, webView: WKWebView, viewportHeight: CGFloat) {
        guard let screen = sheet.screen, viewportHeight.isFinite, viewportHeight > 0 else { return }
        var frame = sheet.frame
        let top = min(frame.maxY, screen.visibleFrame.maxY)
        let available = max(1, top - screen.visibleFrame.minY)
        let height = min(available, frame.height - webView.bounds.height + viewportHeight)
        frame.origin.y = top - height
        frame.size.height = height
        sheet.setFrame(frame, display: true)
    }
}
