import AppKit
import SwiftUI

/// The setup window, its own scene so Settings, the quick switcher and the empty state can all open it. It is a
/// wizard of two steps, This Mac (or a server instead) and one AI; the main bot and the optional bots come after them. Cancel on every step; closing the
/// window counts as Cancel. Return goes on when the step is complete, Escape closes, and only the last button saves the bot
/// (`AppStore.commitSetupWizard`): it then closes the window on the main bot's chat, with the keyboard in its composer.
/// Where the server can give the bots a browser and has none on, the window stays for that one optional offer.
struct SetupView: View {
    static let windowID = "setup"
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openWindow) private var openWindow
    @State private var flow = SetupFlow()
    @State private var savedHostID: String?
    @AccessibilityFocusState private var progressFocused: Bool
    @State private var loginServer: HerdrServer?
    /// A sign-in the server runs for one of its AIs ("Your AIs"), shown in its sheet.
    @State private var aiSignIn: SetupAISignIn?
    @State private var aiGeneration = UUID()
    @State private var readingAIs = false
    @State private var unavailableAIMutations: Set<HerdrAIRow.Mutation> = []
    @State private var testing = false
    /// The Connect test that counts; leaving Connect or starting over makes an older one's answer void.
    @State private var connectRun = UUID()
    @State private var remoteProgress: String?
    private var installingRemote: Bool { remoteProgress != nil }
    /// The server setup under way, and the run that counts: a stopped one says nothing more.
    @State private var remoteSetupTask: Task<Void, Never>?
    @State private var remoteRun = UUID()
    private var remoteCanStop: Bool { WizardCopy.remoteCanStop(at: remoteProgress) }
    @State private var localSetupTask: Task<Void, Never>?
    @State private var failure: String?
    @State private var closed = false
    /// The wizard's last button was pressed and its bots exist: Return in a field and the default button may both ask.
    @State private var finished = false
    /// Nobody asked for this window in this run (`cameBackUnasked`): it closes itself and leaves the first-run state alone.
    @State private var unasked = false
    /// `--render-setup`: start on this state instead of the store's prefill; `presetTesting` shows it with a Test running.
    var preset: SetupFlow?
    var presetTesting = false
    /// The project servers of the server being set up, read with the access key Test used; a render passes a state in.
    @State private var projects: HerdrProjectsModel?
    var presetProjects: HerdrProjectsModel?
    /// The browser of the server being set up, read quietly once Connect reached it; offered when the bots are saved.
    @State private var browser: BrowserBoxSwitch?
    /// A render of a step that scrolls can ask for a taller window, so all of the step is in the picture.
    var presetHeight: CGFloat?

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// The size of the window, and of every render of it.
    static let size = CGSize(width: 620, height: 640)
    /// The smallest size the window can be dragged to.
    static let smallest = CGSize(width: 560, height: 530)
    /// A render of the window at another size than `size`.
    var presetSize: CGSize?
    private var shownSize: CGSize { presetSize ?? CGSize(width: Self.size.width, height: presetHeight ?? Self.size.height) }

    var body: some View {
        AppFrame(title: WizardCopy.frameTitle(flow), subtitle: WizardCopy.frameStep(flow)) {
            SetupStepIndicator(flow: flow).accessibilityFocused($progressFocused)
        } content: {
            pages
        }
        .environment(\.framePresentation, .page)
        .frame(minWidth: preset == nil ? Self.smallest.width : shownSize.width, idealWidth: shownSize.width,
               maxWidth: preset == nil ? .infinity : shownSize.width,
               minHeight: preset == nil ? Self.smallest.height : shownSize.height, idealHeight: shownSize.height,
               maxHeight: preset == nil ? .infinity : shownSize.height)
        .onAppear { if Self.cameBackUnasked(preset: preset, generation: store.setupGeneration) { closeUnasked() } else { restart() } }
        .onChange(of: store.setupGeneration) { _, _ in unasked = false; restart() }
        .onChange(of: failure) { _, reason in
            if let reason { AccessibilityNotification.Announcement(reason).post() }
        }
        .onChange(of: flow.herdrFailure) { _, reason in
            if let reason { AccessibilityNotification.Announcement(reason).post() }
        }
        .onChange(of: flow.herdrServer) { _, server in unavailableAIMutations = []; readBrowser(on: server) }
        .onChange(of: flow.step, initial: true) { _, step in
            readProjects(step); progressFocused = true
            if step == .ais, preset == nil { readAIs() }
        }
        // However the sign-in ends, the AIs are read again.
        .sheet(item: $aiSignIn, onDismiss: { readAIs() }) { target in
            AISignInSheet(server: target.server, key: target.key, start: target.start) {}
        }
        .sheet(item: $loginServer) { server in
            SSHLoginSheet(server: server) { signedIn in
                flow.herdr.sshDestination = signedIn.sshUser + "@" + signedIn.sshHost
                testHerdr()
            }
        }
        .onAppear { closed = false }
        .onDisappear { closed = true; cancelDownloads(); if !unasked, !finished, !MoveToApplicationsModel.shared.isLeaving { FirstRun.dismissed(store.defaults, hasBots: FirstRun.hasRealAgents(store.bots)) }; abandonHerdr() }
    }

    private var pages: some View {
        VStack(spacing: 0) {
            ScrollView(.vertical) {
                stepContent
                    .id(flow.step)
                    .transition(.opacity)
                    .frame(maxWidth: .infinity, alignment: .top)
                    .padding(.horizontal, 44).padding(.top, 26).padding(.bottom, 20)
            }
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.18), value: flow.step)
            .scrollBounceBehavior(.basedOnSize).disabled(installingRemote)
            if preset == nil, flow.step == .welcome || flow.step == .herdr, flow.localSetup?.isWorking != true, !installingRemote {
                MoveToApplicationsBanner().padding(.horizontal, 24).padding(.bottom, 10)
            }
            if let failure {
                SetupInlineBanner(symbol: "exclamationmark.triangle.fill", text: failure, tone: .caution)
                    .padding(.horizontal, 24)
                    .padding(.bottom, 10)
            }
            Divider()
            footer.padding(.horizontal, 20).padding(.vertical, 14).disabled(installingRemote && !remoteCanStop)
        }
    }

    /// Looking around with sample bots, while nothing real is set up.
    private var samplesAction: (() -> Void)? { !store.hasRealBots && !store.herdrConfigured ? { exploreWithSamples() } : nil }

    /// Nothing to choose where the server is already set up.
    private var choosePlace: ((HerdrServer.Kind) -> Void)? {
        guard savedHostID == nil else { return nil }
        return { kind in pickPlace(kind) }
    }
    private var chooseCloud: (() -> Void)? {
        guard savedHostID == nil else { return nil }
        return { pickManagedCloud() }
    }

    @ViewBuilder private var stepContent: some View {
        switch flow.step {
        case .welcome:
            SetupSavedServerStep(saved: store.herdrServers, savedHostID: $savedHostID, advance: connectToSaved)
        case .herdr:
            if flow.managedCloudSelected, let cloudState = flow.managedCloudState {
                SetupManagedCloudStep(state: cloudState)
            } else {
                VStack(spacing: 12) {
                    if flow.showsResumeHint {
                        SetupResumeHint().font(.callout)
                    }
                    SetupHerdrStep(flow: $flow, testing: testing, remoteProgress: remoteProgress, test: testHerdr,
                                   pick: choosePlace, pickCloud: chooseCloud,
                                   exploreSamples: samplesAction)
                }
            }
        case .ais:
            SetupAIsStep(flow: $flow, reading: readingAIs, install: installAI, add: addAI, signIn: signInAI, again: { failure = nil; readAIs(refreshOffer: true, retryRoutes: true, refreshVersions: true) }, update: updateAI, checkUpdates: { failure = nil; readAIs(refreshOffer: false, retryRoutes: true, refreshVersions: true) }, unavailableMutations: unavailableAIMutations, exploreSamples: samplesAction)
                .disabled(readingAIs)
        case .mainBot:
            SetupMainBotStep(flow: $flow, submit: leaveMainBot)
        case .moreBots:
            SetupMoreBotsStep(flow: $flow)
        case .projects:
            if let model = presetProjects ?? projects {
                SetupProjectsStep(flow: $flow, model: model)
            }
        case .browser:
            if let browser, let server = flow.herdrServer {
                SetupBrowserStep(model: browser, server: server, store: store, main: flow.mainBotName)
            }
        }
    }

    /// macOS brings back the windows that were open when an app was killed or the Mac restarted. Every way to this
    /// window goes through `AppStore.openSetup`, which counts; a setup window that shows before anything asked for it
    /// in this run is such a returned one, and the wizard must not come back by itself on an install that is set up.
    static func cameBackUnasked(preset: SetupFlow?, generation: Int) -> Bool { preset == nil && generation == 0 }

    /// Closes the returned window a moment later, unless the launch has asked for the wizard meanwhile (a first run).
    private func closeUnasked() {
        unasked = true
        DispatchQueue.main.async {
            guard store.setupGeneration == 0 else { unasked = false; restart(); return }
            closeWindow()
        }
    }

    /// Closes this window: through SwiftUI, and directly when it is still there a moment later.
    private func closeWindow() {
        dismiss()
        DispatchQueue.main.async { setupWindow?.close() }
    }

    private var setupWindow: NSWindow? { NSApp?.windows.first { $0.isVisible && $0.title == SetupCopy.windowTitle } }

    /// Back on the left, Cancel and the default button (Return) on the right. Where the person is, is said once, at the top.
    private var footer: some View {
            HStack(spacing: 10) {
                if flow.canGoBack {
                    Button(SetupCopy.back, action: back)
                        .disabled(flow.localSetup?.isInstalling == true || flow.aiMutationWorking)
                }
                Spacer()
                // The browser is offered after everything is saved: there is nothing left to cancel.
                if flow.step != .browser {
                    Button(SetupCopy.cancel, action: cancel).keyboardShortcut(.cancelAction).disabled(flow.localSetup?.isInstalling == true)
                }
                switch flow.step {
                case .welcome:
                    Button(WizardCopy.next, action: connectToSaved).buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                case .herdr:
                    if flow.managedCloudSelected, let cloudState = flow.managedCloudState {
                        switch cloudState {
                        case .comingSoon:
                            Button(ManagedHosting.cloudUseThisMacButton, action: switchManagedCloudToLocal)
                                .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                        case .readyToLaunch:
                            Button(ManagedHosting.cloudUseThisMacButton, action: switchManagedCloudToLocal)
                            Button(ManagedHosting.cloudLaunchButton, action: launchManagedCloud)
                                .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                        case .provisioning:
                            Button(ManagedHosting.cloudLaunching, action: {})
                                .buttonStyle(.appleProminent).disabled(true)
                        case .failed:
                            Button(ManagedHosting.cloudUseThisMacButton, action: switchManagedCloudToLocal)
                            Button(ManagedHosting.cloudRetryButton, action: launchManagedCloud)
                                .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                        }
                    } else if let setup = flow.localSetup {
                        if setup.canStopDownload {
                            Button(L10n.tr("Stop"), action: cancelLocalDownload)
                        } else {
                            Button(localSetupButton(for: setup), action: setUpThisMac).buttonStyle(.appleProminent)
                                .disabled(setup.isWorking || testing || flow.herdr.problem != nil).keyboardShortcut(.defaultAction)
                        }
                    } else if installingRemote {
                        Button(L10n.tr("Stop"), action: stopRemoteSetup)
                    } else if let server = flow.sshSetupTarget, !testing {
                        Button(SetupCopy.testAgain, action: testHerdr)
                        Button(WizardCopy.setUpServer) { installRemote(server) }.buttonStyle(.appleProminent)
                    } else if flow.herdrReady, !testing {
                        Button(WizardCopy.next) { failure = nil; flow.apply(.advance) }
                            .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                    } else {
                        Button(testing ? SetupCopy.testing : flow.herdrOutcome != nil ? SetupCopy.testAgain : SetupCopy.test, action: testHerdr).buttonStyle(.appleProminent)
                            .disabled(testing || flow.herdr.problem != nil).keyboardShortcut(.defaultAction)
                    }
                case .ais:
                    if store.setupForGrok {
                        Button("Import from Grok Bot", action: startGrokImport)
                            .buttonStyle(.appleProminent)
                            .disabled(readingAIs || flow.grokDestination == nil)
                            .keyboardShortcut(.defaultAction)
                        Button(WizardCopy.next) { failure = nil; flow.apply(.advance) }
                            .disabled(readingAIs || !flow.aisReady)
                    } else if flow.quickStart != nil {
                        Button(WizardCopy.customizeBot) { failure = nil; flow.apply(.advance) }.disabled(readingAIs)
                        Button(WizardCopy.startChatting, action: startChatting).buttonStyle(.appleProminent)
                            .disabled(readingAIs).keyboardShortcut(.defaultAction)
                    } else {
                        Button(WizardCopy.next) { failure = nil; flow.apply(.advance) }.buttonStyle(.appleProminent)
                            .disabled(readingAIs || !flow.aisReady)
                            .keyboardShortcut(.defaultAction)
                    }
                case .mainBot:
                    if !flow.isLastWizardStep && flow.herdrOffer != nil {
                        Button(L10n.tr("More options")) { failure = nil; flow.apply(.advance) }.disabled(!flow.mainBotReady)
                    }
                    Button(failure == nil ? finishTitle : "Retry saving bot", action: leaveMainBot).buttonStyle(.appleProminent)
                        .disabled(!flow.mainBotReady).keyboardShortcut(.defaultAction)
                case .moreBots:
                    if !flow.isLastWizardStep && flow.moreChosen.isEmpty {
                        Button(WizardCopy.skipForNow) { failure = nil; flow.skipOptionalStep() }
                    }
                    Button(flow.isLastWizardStep ? (failure == nil ? finishTitle : "Retry saving bot") : WizardCopy.next) {
                        if flow.isLastWizardStep { finishWizard() } else { failure = nil; flow.apply(.advance) }
                    }
                    .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                case .projects:
                    Button(failure == nil ? (flow.mainProjects.isEmpty ? "Finish without projects" : finishTitle) : "Retry saving bot", action: finishWizard).buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
                case .browser:
                    if let browser { SetupBrowserFooter(model: browser, close: closeWindow) }
                }
            }.controlSize(.large)
    }

    /// The wizard's last button says what it creates: the main bot alone, the main bot and the ticked ones, or (with
    /// a main bot that stays) only the ticked ones.
    private var finishTitle: String {
        let more = flow.moreChosen.count
        if flow.keptMainBot != nil { return more == 0 ? WizardCopy.finish : WizardCopy.addBots(more) }
        return more == 0 ? (flow.mainBotName.isEmpty ? WizardCopy.createMain : WizardCopy.create(flow.mainBotName)) : WizardCopy.createBots(more + 1)
    }

    /// Preselect a known host without opening a tunnel or reading a secret on launch.
    private func restart() {
        cancelDownloads()
        abandonHerdr()
        testing = presetTesting; failure = nil; finished = false; projects = nil; browser = nil; aiSignIn = nil; connectRun = UUID()
        savedHostID = preset == nil && store.herdrConfigured ? store.theHerdrServer.id : nil
        flow = preset ?? (savedHostID != nil ? .savedServer : store.hasRealBots ? SetupFlow() : FirstRun.resume(in: store.defaults))
        aiGeneration = UUID(); readingAIs = false; unavailableAIMutations = []
        lookAtThisMac()
    }

    /// This Mac needs nothing chosen or typed, so looking for its service starts with the window. It only looks:
    /// nothing is installed before "Set Up This Mac" is pressed.
    private func lookAtThisMac() {
        guard preset == nil, flow.step == .herdr, flow.place == .local, !flow.managedCloudSelected, savedHostID == nil else { return }
        testHerdr()
    }

    /// On "Where are your projects?" the server's project servers are read with the access key Test used (the server
    /// may not be saved yet). Back on Connect or before it, another server may follow, so the reading is dropped.
    private func readProjects(_ step: SetupFlow.Step) {
        if step == .welcome || step == .herdr { projects = nil; return }
        guard step == .projects, projects == nil, presetProjects == nil, let server = flow.herdrServer else { return }
        let key = flow.herdrKey, store = store
        projects = HerdrProjectsModel { try store.herdrClient(for: server, token: key) }
    }

    /// Asks the connected server once, beside the other steps, whether its bots could have a browser. No answer, an
    /// older server or a browser that is on already: nothing is offered and nothing waits.
    private func readBrowser(on server: HerdrServer?) {
        browser = nil
        guard preset == nil, let server else { return }
        let key = flow.herdrKey, store = store, model = BrowserBoxSwitch()
        model.client = { try store.herdrClient(for: server, token: key) }
        model.installPlace = BrowserBoxSwitch.installPlace(for: server)
        browser = model
        Task { await model.readOffer() }
    }

    private func cancel() { cancelDownloads(); FirstRun.dismissed(store.defaults, hasBots: FirstRun.hasRealAgents(store.bots)); abandonHerdr(); dismiss() }

    private func exploreWithSamples() {
        cancelDownloads()
        FirstRun.dismissed(store.defaults, hasBots: FirstRun.hasRealAgents(store.bots))
        abandonHerdr()
        store.loadSamples()
        showMainWindow()
        closeWindow()
    }

    private func back() {
        cancelDownloads()
        failure = nil
        let tested = flow.herdrServer, left = flow.step
        flow.apply(.back)
        guard left == .herdr || flow.step == .welcome else { return }
        testing = false; connectRun = UUID()
        if preset == nil { store.defaults.removeObject(forKey: FirstRun.routeKey) }
        store.abandonSetupHerdr(tested)
        lookAtThisMac()
    }

    /// Closes the forward Connect's Test opened, unless the last button saved its server.
    private func abandonHerdr() { store.abandonSetupHerdr(flow.herdrServer) }

    /// Continue on the server that is already set up.
    private func connectToSaved() {
        guard flow.step == .welcome else { return }
        failure = nil
        guard let savedHostID, let server = store.herdrServer(id: savedHostID) else { restart(); return }
        flow.connectToSaved(server)
        testHerdr()
    }

    /// "Use a server instead", and the ways to reach one. Only the kind of place is remembered for the next launch.
    private func pickPlace(_ kind: HerdrServer.Kind) {
        guard leaveThisMac() else { return }
        if !store.hasRealBots { store.defaults.set(kind.rawValue, forKey: FirstRun.routeKey) }
        flow.apply(.pickHerdr(kind))
        lookAtThisMac()
    }

    private func pickManagedCloud() {
        guard leaveThisMac() else { return }
        flow.apply(.pickManagedCloud)
    }

    /// The check of the place that is left counts no more. Not while something is being installed.
    private func leaveThisMac() -> Bool {
        guard preset == nil, flow.step == .herdr, !installingRemote, flow.localSetup?.isWorking != true else { return false }
        store.abandonSetupHerdr(flow.herdrServer)
        testing = false; connectRun = UUID(); failure = nil
        return true
    }

    private func switchManagedCloudToLocal() {
        failure = nil
        if preset == nil, !store.hasRealBots {
            store.defaults.set(HerdrServer.Kind.local.rawValue, forKey: FirstRun.routeKey)
        }
        flow.apply(.switchManagedCloudToLocal)
        testHerdr()
    }

    private func launchManagedCloud() {
        guard flow.managedCloudSelected else { return }
        failure = nil
        guard ManagedHosting.isAvailable else {
            flow.apply(.managedCloud(.comingSoon))
            return
        }
        // Provisioner hook connects here when ManagedHosting.isAvailable is enabled.
        flow.apply(.managedCloud(.comingSoon))
    }

    /// Connect's Test, and the reading of a server that was set up before (the window then waits on the main bot).
    private func testHerdr() {
        guard flow.herdr.problem == nil, !testing, !installingRemote else { return }
        flow.showsResumeHint = false
        let typed = flow.herdr, step = flow.step
        testing = true; failure = nil
        Task { await checkHerdr(typed, step: step) }
    }

    private func installRemote(_ server: HerdrServer) {
        guard !testing, !installingRemote, flow.sshSetupTarget == server else { return }
        let draft = flow.herdr, run = UUID()
        remoteRun = run
        remoteProgress = WizardCopy.checkingRemote
        failure = nil
        remoteSetupTask = Task {
            defer { if remoteRun == run { remoteProgress = nil; remoteSetupTask = nil } }
            do {
                let warning = try await store.installHerdrWorkspace(server) { if remoteRun == run { remoteProgress = $0 } }
                guard !closed, remoteRun == run, flow.sshSetupTarget == server else { return }
                remoteProgress = WizardCopy.checkingRemoteAIs
                failure = warning
                testing = true
                await checkHerdr(draft, step: .herdr, serverID: server.id)
            } catch {
                guard !closed, remoteRun == run, flow.sshSetupTarget == server else { return }
                failure = error.localizedDescription
            }
        }
    }

    /// Stops a server's setup while it still only looks and downloads. Once the program is sent, it is let finish.
    private func stopRemoteSetup() {
        guard remoteCanStop else { return }
        remoteRun = UUID()
        remoteSetupTask?.cancel(); remoteSetupTask = nil
        remoteProgress = nil
    }

    private func cancelDownloads() { cancelLocalDownload(); stopRemoteSetup() }

    private func checkHerdr(_ typed: HerdrServerDraft, step: SetupFlow.Step, installReceipt: HerdrLocalReport? = nil, serverID: String? = nil) async {
        var draft = typed
        let run = connectRun
        // This Mac's usual port can lead to another server: its own port is found before anything is asked.
        if let port = await store.thisMacPort(for: typed), !closed, !Task.isCancelled, connectRun == run, flow.step == step, flow.herdr == typed {
            flow.localMovedFrom = Int(typed.port.trimmingCharacters(in: .whitespaces)); flow.herdr.port = String(port); draft = flow.herdr
        }
        guard connectRun == run else { return }
        guard !Task.isCancelled else { testing = false; return }
        let outcome = await store.testSetupHerdr(draft, serverID: serverID, discoverModels: step != .herdr || draft.kind != .local)
        guard connectRun == run else {
            // Another place was chosen meanwhile. A forward this check opened is closed; This Mac has none.
            if case .connected(let server, _, _) = outcome, server.kind != .local { store.abandonSetupHerdr(server) }
            return
        }
        let current = !closed && !Task.isCancelled && flow.step == step && flow.herdr == draft
        if step != .mainBot || !current { testing = false }
        if current, flow.localSetup == .working(.checkingConnection) { flow.apply(.localSetup(nil)) }
        guard case .connected(let server, let key, let offer) = outcome else {
            testing = false
            guard current else { return }
            flow.apply(.herdrTest(outcome))
            // The service on this Mac answers and what it runs the bots with does not: setting up again starts it.
            if Self.canRepair(outcome, draft: draft, installed: store.localService.isPlaced) { flow.apply(.localSetup(.failed(WizardCopy.macStopped))) }
            if case .sshLoginRequired(let server) = outcome { loginServer = server }
            if case .nothingHere = outcome, draft.kind == .local, flow.localSetup == nil { flow.apply(.localSetup(.offer(hasCore: store.localService.hasCore))) }
            return
        }
        guard current else { store.abandonSetupHerdr(server); return }
        let rows = step == .mainBot ? await store.readServerAIs(on: server, key: key, offer: offer) : nil
        testing = false
        guard !closed, !Task.isCancelled, flow.step == step, flow.herdr == draft else {
            store.abandonSetupHerdr(server)
            return
        }
        let existing = store.setupHerdrBots(on: server)
        flow.apply(.herdrTest(outcome, bots: existing))
        if existing.count == 1, let only = existing.first, only.needsFirstConnection { flow.mainBot.keep = only.id }
        if let rows { flow.apply(.aiRows(rows)) }
        if step == .ais { readAIs() }
        if server.kind == .local, step == .herdr {
            testing = true
            let report: HerdrLocalReport?
            if let installReceipt { report = installReceipt } else { report = await store.localReport(port: server.port) }
            guard !closed, flow.step == step, flow.herdr == draft, flow.herdrServer == server else { testing = false; return }
            testing = false
            flow.apply(.localReport(report))
        }
        // Connected: there is nothing to decide here, so the window goes on. Back shows what was connected.
        if step == .herdr { flow.apply(.advance) }
    }

    /// Whether setting this Mac up again is the way out of what Connect found.
    static func canRepair(_ outcome: HerdrSetupOutcome, draft: HerdrServerDraft, installed: Bool) -> Bool {
        guard installed, draft.kind == .local, let server = draft.server(id: ""), case .failed(let line) = outcome else { return false }
        return line == HerdrSetupProblem.noCore.line(for: server)
    }

    private func localSetupButton(for setup: HerdrLocalSetup) -> String {
        switch setup {
        case .offer: WizardCopy.setUp
        case .working: WizardCopy.settingUp
        case .stopped, .failedDownload, .failed: SetupCopy.testAgain
        }
    }

    private func cancelLocalDownload() {
        // Once Herdr Core is here, the program changes LaunchAgents and templates: let that transaction finish.
        if flow.localSetup == .working(.fetchingCore), store.localService.hasCore { flow.apply(.localSetup(.working(.installing))) }
        guard flow.localSetup?.isInstalling != true else { return }
        if let localSetupTask {
            localSetupTask.cancel()
            if flow.localSetup?.canStopDownload == true { flow.apply(.localSetup(.stopped)) }
        }
    }

    /// The one button of a Mac where nothing runs yet. It fetches the service, checks it, has it set this Mac up,
    /// and then connects as it would have.
    private func setUpThisMac() {
        guard flow.step == .herdr, flow.herdr.kind == .local, localSetupTask == nil, let server = flow.herdr.server(id: "") else { return }
        let draft = flow.herdr, answers = flow.localAnswers
        let retryInstall = if case .failed? = flow.localSetup { true } else { false }
        failure = nil; flow.apply(.localSetup(.working(.checkingRelease)))
        if !store.hasRealBots { store.defaults.set(HerdrServer.Kind.local.rawValue, forKey: FirstRun.routeKey) }
        localSetupTask = Task {
            defer { localSetupTask = nil }
            do {
                let report = try await store.setUpThisMac(port: server.port, answerFirstTime: answers, retryInstall: retryInstall) { step in
                    if !closed, !Task.isCancelled, flow.herdr == draft { flow.apply(.localSetup(.working(step))) }
                }
                guard !closed, !Task.isCancelled, flow.step == .herdr, flow.herdr == draft else { return }
                flow.apply(.localReport(report)); flow.apply(.localSetup(.working(.checkingConnection)))
                testing = true
                await checkHerdr(draft, step: .herdr, installReceipt: report)
            } catch {
                guard !closed, !Task.isCancelled, flow.step == .herdr, flow.herdr == draft else { return }
                let step: HerdrLocalSetup.Step? = if case .working(let step)? = flow.localSetup { step } else { nil }
                flow.apply(.localSetup(HerdrLocalSetup.failure(error, during: step)))
            }
        }
    }

    /// "Your AIs": reads each AI of the server again, and with `refreshOffer` first what the server offers (an AI
    /// installed or added since has a template now). An offer failure leaves Check again available.
    private func readAIs(refreshOffer: Bool = false, retryRoutes: Bool = false, refreshVersions: Bool = false) {
        guard flow.step == .ais, refreshOffer || !flow.aiMutationWorking,
              let server = flow.herdrServer else { return }
        let generation = UUID(), draft = flow.herdr
        let needsOffer = refreshOffer || flow.aiOfferNeedsRefresh
        aiGeneration = generation
        readingAIs = true
        Task {
            defer { if aiGeneration == generation { readingAIs = false } }
            if needsOffer {
                let outcome = await store.testSetupHerdr(draft, serverID: server.id, discoverModels: draft.kind != .local)
                guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdr == draft else { return }
                if case .connected(let again, _, _) = outcome, again == server {
                    flow.apply(.herdrTest(outcome, bots: flow.herdrBots))
                } else {
                    flow.apply(.aiOfferRefreshFailed)
                    if case .sshLoginRequired(let target) = outcome { loginServer = target }
                    if case .failed(let reason) = outcome {
                        failure = reason
                    } else {
                        failure = "Could not refresh the server’s AIs. Check again or go back to Connect."
                    }
                    return
                }
            }
            let rows = await store.readServerAIs(on: server, key: flow.herdrKey, offer: flow.herdrOffer, refresh: refreshVersions)
            guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server else { return }
            if retryRoutes { unavailableAIMutations = [] }
            flow.apply(.aiRows(rows))
        }
    }

    private func installAI(_ row: HerdrAIRow) { changeAI(row, mutation: .install) }
    private func addAI(_ row: HerdrAIRow) { changeAI(row, mutation: .add) }

    /// Updates one allowlisted AI CLI on the server in-place without interrupting active bot sessions.
    private func updateAI(_ row: HerdrAIRow) {
        guard flow.step == .ais, !readingAIs, !flow.aiOfferNeedsRefresh, !flow.aiMutationWorking,
              !unavailableAIMutations.contains(.update), row.canStartUpdate,
              let server = flow.herdrServer,
              var client = try? store.herdrClient(for: server, token: flow.herdrKey) else { return }
        let draft = flow.herdr
        let generation = UUID()
        client.beforeMutation = {
            guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else {
                throw CancellationError()
            }
        }
        aiGeneration = generation
        var working = row
        working.beginUpdate()
        flow.apply(.aiRow(working))
        failure = nil
        Task {
            do {
                let answer = try await client.updateServerAI(row.id)
                if server.kind == .local { store.serverAIRevision += 1 }
                guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else { return }
                working.applyUpdateResult(answer)
                flow.apply(.aiRow(working))
            } catch {
                guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else { return }
                var failed = row
                if (error as? HerdrClient.Failure)?.isMissingAIMutationRoute == true {
                    unavailableAIMutations.insert(.update)
                    failed.updateStatus = nil
                    failure = nil
                } else {
                    failed.failUpdate(error.localizedDescription)
                }
                flow.apply(.aiRow(failed))
            }
        }
    }

    /// Installs or adds one AI on the server, then reads them all again.
    private func changeAI(_ row: HerdrAIRow, mutation: HerdrAIRow.Mutation) {
        guard flow.step == .ais, !readingAIs, !flow.aiOfferNeedsRefresh, !flow.aiMutationWorking,
              !unavailableAIMutations.contains(mutation),
              let server = flow.herdrServer,
              var client = try? store.herdrClient(for: server, token: flow.herdrKey) else { return }
        switch mutation {
        case .add:
            guard row.canAdd, row.state == .notAdded || row.needsPreparationRetry else { return }
        case .install:
            guard case .notInstalled(canInstall: true, _) = row.state else { return }
        case .update:
            return
        }
        let draft = flow.herdr
        let generation = UUID()
        client.beforeMutation = {
            guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else {
                throw CancellationError()
            }
        }
        aiGeneration = generation
        var working = row; working.state = .working
        flow.apply(.aiRow(working)); failure = nil
        let (started, reader) = (working, client)
        let progress = mutation == .install ? Task { await followInstall(of: started, client: reader, generation: generation) } : nil
        Task {
            defer { progress?.cancel() }
            do {
                let answer = switch mutation {
                case .add: try await client.addServerAI(row.id)
                case .install: try await client.installServerAI(row.id)
                case .update: try await client.updateServerAI(row.id)
                }
                if server.kind == .local { store.serverAIRevision += 1 }
                guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else { return }
                if row.isCodex {
                    working.recordPreparation(answer)
                    flow.apply(.aiRow(working))
                } else {
                    failure = answer.preparation?.first(where: { !$0.done })?.why
                }
                readAIs(refreshOffer: true)
            } catch {
                guard !closed, aiGeneration == generation, flow.step == .ais, flow.herdrServer == server, flow.herdr == draft else { return }
                flow.apply(.aiRow(row))
                if (error as? HerdrClient.Failure)?.isMissingAIMutationRoute == true {
                    unavailableAIMutations.insert(mutation)
                    failure = nil
                } else {
                    failure = error.localizedDescription
                }
            }
        }
    }

    /// Shows how far the server's download is while its install request is open. An older server cannot say; the row
    /// then keeps saying that it is working.
    private func followInstall(of row: HerdrAIRow, client: HerdrClient, generation: UUID) async {
        while !Task.isCancelled {
            do {
                try await Task.sleep(for: .seconds(1))
                let progress = try await client.serverAIInstallProgress(row.id)
                guard !Task.isCancelled, !closed, aiGeneration == generation, flow.step == .ais,
                      flow.aiRows?.first(where: { $0.id == row.id })?.state == .working else { return }
                var moved = row; moved.installProgress = progress
                flow.apply(.aiRow(moved))
            } catch {
                // One reading that failed is not the end of the download.
                if (error as? HerdrClient.Failure)?.isMissingAIMutationRoute == true { return }
            }
        }
    }

    /// Starts the AI's own sign-in on the server and shows it; closing the sheet reads the AIs again.
    private func signInAI(_ row: HerdrAIRow) {
        guard flow.step == .ais, !readingAIs, !flow.aiOfferNeedsRefresh, !flow.aiMutationWorking,
              let server = flow.herdrServer, let template = row.template,
              let client = try? store.herdrClient(for: server, token: flow.herdrKey) else { return }
        let key = flow.herdrKey
        let draft = flow.herdr
        let generation = UUID()
        aiGeneration = generation
        var working = row; working.state = .working
        flow.apply(.aiRow(working))
        failure = nil
        Task {
            do {
                let start = try await client.startSignIn(template: template, localBrowser: server.kind == .local)
                guard !closed, aiGeneration == generation,
                      flow.herdrServer == server, flow.herdr == draft else { return }
                flow.apply(.aiRow(row))
                if flow.step == .ais, !readingAIs, !flow.aiOfferNeedsRefresh {
                    aiSignIn = SetupAISignIn(server: server, key: key, start: start)
                }
            } catch {
                guard !closed, aiGeneration == generation,
                      flow.herdrServer == server, flow.herdr == draft else { return }
                flow.apply(.aiRow(row))
                if flow.step == .ais {
                    failure = error.localizedDescription
                }
            }
        }
    }

    /// Return in the name field creates the main bot. More options opens the remaining steps.
    private func leaveMainBot() {
        guard flow.step == .mainBot, flow.mainBotReady else { return }
        failure = nil
        finishWizard()
    }

    /// "Start Chatting": the first bot as suggested, and its chat. If saving fails the window stays on the bot's own
    /// screen with the reason and a button that tries again.
    private func startChatting() {
        guard flow.quickStart != nil, !readingAIs else { return }
        failure = nil
        flow.apply(.advance)
        finishWizard()
    }

    /// The wizard's one write: the server, the main bot and the ticked bots. Then the main window shows the main
    /// bot's chat with the keyboard in its composer.
    private func finishWizard() {
        guard flow.step == .mainBot || flow.isLastWizardStep, flow.mainBotReady, !finished else { return }
        failure = nil
        do {
            let main = try store.commitSetupWizard(server: flow.herdrServer, key: flow.herdrKey, main: flow.mainBot,
                                                   more: flow.moreChosen, offer: flow.herdrOffer, aiRows: flow.assignmentAIRows,
                                                   projects: flow.step == .projects ? flow.mainProjects : [])
            finished = true
            store.open(main); store.composerFocus = main.id
            showMainWindow()
            guard browser?.offersInSetupWindow == true else { closeWindow(); return }
            // The main bot's chat is open behind; this window keeps only the offer.
            flow.offerBrowser()
            DispatchQueue.main.async { setupWindow?.makeKeyAndOrderFront(nil) }
        } catch { failure = SetupCopy.failed }
    }

    private func startGrokImport() {
        guard !finished, !readingAIs, let destination = flow.grokDestination,
              let server = destination.testedHost else { return }
        store.saveHerdrServer(server, token: flow.herdrKey)
        store.grokDestination = destination
        finished = true
        showMainWindow()
        closeWindow()
        store.showingGrokImport = true
    }

    private func showMainWindow() {
        NSApp.activate(ignoringOtherApps: true)
        if let window = NSApp.windows.first(where: { $0.title == AppConstants.name }) { window.makeKeyAndOrderFront(nil) } else { openWindow(id: ContentView.windowID) }
    }
}

/// A sign-in the wizard started on the server it sets up, which may not be saved yet: hence its access key.
struct SetupAISignIn: Identifiable {
    let server: HerdrServer
    let key: String?
    let start: HerdrClient.SignInStart
    var id: HerdrClient.AgentRef { start.agent }
}

struct SetupResumeHint: View {
    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "arrow.counterclockwise.circle.fill")
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            Text(WizardCopy.resume).foregroundStyle(.secondary)
                .lineLimit(nil).multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous)
                .strokeBorder(Color.primary.opacity(0.07), lineWidth: 1)
        }
    }
}
