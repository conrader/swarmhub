import SwiftUI

/// Settings → Server: THE server (one server, 0.8.154) and its parts, one at a time: its connection (name, access key
/// in the Keychain, Test, starter bots), its AIs, its helper settings (`HerdrHelperPolicySection`), its skill library
/// (`HerdrSkillsSection`) and its project servers (`HerdrProjectsSection`). "Change server…" replaces it with another
/// machine, over SSH or by address; nothing adds a second one. This Mac's own service, when it is not THE server, can
/// be removed here too.
struct HerdrSettingsSection: View {
    /// What of a server is showing: one subject each.
    enum Part: String, CaseIterable, Identifiable {
        case connection = "Connection", bots = "Bots", ais = "AIs", helpers = "Helpers", skills = "Skills", projects = "Projects"
        case browser = "Browser", phone = "iPhone", data = "Import and backups"
        var id: String { rawValue }
        var title: String { L10n.tr(rawValue) }
    }
    private static let addID = "+"

    @EnvironmentObject private var store: AppStore
    @AppStorage(HerdrBackend.templateKey) private var template = ""
    @State private var templates: [HerdrClient.Template] = []
    @State private var templatesServer: HerdrServer?
    @State private var draft = HerdrServerDraft(kind: .ssh); @State private var adding = false; @State private var addResult = ""; @State private var addFailed = false
    /// The server whose parts show (nil: the first), or `addID` for the form that adds one.
    @State private var setupOffer: (draft: HerdrServerDraft, server: HerdrServer)?
    @State private var chosen: String?
    @State private var loginServer: HerdrServer?
    @State private var part: Part
    @Binding private var serverAIsRequest: HerdrServer?
    @Binding private var partRequest: Part?
    @State private var localRemoval = false

    /// `chosen` and `part` (renders) open the section on one server's part, or on adding (`"+"`).
    init(chosen: String? = nil, part: Part = .connection, serverAIsRequest: Binding<HerdrServer?> = .constant(nil),
         partRequest: Binding<Part?> = .constant(nil)) {
        _chosen = State(initialValue: chosen)
        _part = State(initialValue: part)
        _serverAIsRequest = serverAIsRequest
        _partRequest = partRequest
    }

    var body: some View {
        // One server (0.8.154): THE server only. "Change server…" opens the form that replaces it; nothing adds a second.
        let theServer = store.theHerdrServer, current: HerdrServer? = chosen == Self.addID ? nil : theServer
        // Optional blocks mount to load their capabilities. Only visible rows add group spacing.
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .center, spacing: 12) {
                Text("Where your bots run. From there they reach your other machines over SSH.")
                    .font(.callout)
                    .foregroundStyle(AppColor.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 10)
                if current == nil {
                    Button(addResult.isEmpty || addFailed ? "Cancel" : "Done") { chosen = nil; addResult = ""; addFailed = false }
                        .buttonStyle(.appleSecondary)
                        .disabled(adding)
                } else {
                    Button("Change server…") { draft = HerdrServerDraft(kind: .ssh); addResult = ""; addFailed = false; chosen = Self.addID }
                        .buttonStyle(.appleSecondary)
                        .help("Use another machine as your server. Your bots move with it; there is still one server.")
                }
            }
            .padding(.bottom, SettingsMetrics.sectionSpacing)
            if let current {
                VStack(alignment: .leading, spacing: 16) {
                    // phase 2: remove — "Move bots to another server…" and the routine-move recovery are not offered with one server.
                    SegmentedChoice(title: L10n.tr("Part of %@", current.name), options: Part.allCases.map { ($0, $0.title) }, selection: $part)
                    switch part {
                    case .connection:
                        VStack(alignment: .leading, spacing: 0) {
                            HerdrServerSection(server: current, canRemove: false) { loaded in
                                guard store.theHerdrServer == current else { return }
                                templates = loaded
                                templatesServer = current
                            }
                            // This Mac's own service is no longer used once THE server is elsewhere; it is never removed by itself.
                            if theServer.kind != .local, store.localService.isPlaced || localRemoval {
                                LocalServiceRemoval(shown: $localRemoval).padding(.top, SettingsMetrics.sectionSpacing)
                            }
                        }.id(current.id)
                    case .bots:
                        VStack(alignment: .leading, spacing: 0) {
                            mainBotPicker(on: current)
                            newBots(on: current).padding(.top, SettingsMetrics.sectionSpacing)
                            HerdrAllBotsModelBlock(server: current)
                        }.id(current.id)
                    case .ais:
                        HerdrServerAIsBlock(server: current, openConnection: { part = .connection }).id(current)
                    case .helpers:
                        VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
                            HerdrHelperPolicySection(server: current, named: false)
                            HerdrHelperKindsSection(server: current)
                            HerdrHelperDefaultsSection(server: current)
                        }.id(current.id)
                    case .skills: HerdrSkillsSection(server: current, named: false).id(current.id)
                    case .projects: HerdrProjectsSection(server: current, named: false).id(current.id)
                    // These blocks show nothing on a server that lacks them, so the part says what it is for.
                    case .browser:
                        VStack(alignment: .leading, spacing: 0) {
                            subject(L10n.tr("A browser on your server that your bots can use."))
                            BrowserBoxServerBlock(server: current)
                        }.id(current.id)
                    case .phone:
                        VStack(alignment: .leading, spacing: 0) {
                            subject(L10n.tr("Your iPhone, and how you hear from your bots while the app on this Mac is closed."))
                            PhonePairingBlock(server: current)
                            HerdrAlertAddressBlock(server: current)
                        }.id(current.id)
                    case .data:
                        VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
                            subject(L10n.tr("Bring bots from Grok Bot, or go back to a saved copy of your chats."))
                            SettingsGrokSection()
                            SettingsBackupsSection()
                        }
                    }
                }
            } else { addForm }
        }
        .onChange(of: serverAIsRequest, initial: true) { showRequestedAIs() }
        .onChange(of: partRequest, initial: true) { _, requested in
            guard let requested else { return }
            partRequest = nil
            if !adding, loginServer == nil { chosen = nil }
            part = requested
        }
        .sheet(item: $loginServer) { server in
            SSHLoginSheet(server: server) { signedIn in
                draft.sshDestination = signedIn.sshUser + "@" + signedIn.sshHost
                add()
            }
        }
    }

    private func showRequestedAIs() {
        guard let server = serverAIsRequest else { return }
        serverAIsRequest = nil
        guard store.theHerdrServer == server else { return }
        if !adding, loginServer == nil { chosen = nil }
        part = .ais
    }

    private func subject(_ text: String) -> some View {
        Text(text).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true)
    }

    /// What a new bot runs on, by the server's own names. The Connection part reads them when it shows; opened first,
    /// this part reads them itself.
    private func newBots(on server: HerdrServer) -> some View {
        SettingsSectionCard(title: L10n.tr("New bots run on")) {
            if server == templatesServer, !templates.isEmpty {
                HerdrTemplatePicker(selection: $template, templates: templates, defaultName: templates.first?.name, defaultNote: "Default")
            } else {
                subject(L10n.tr("Shown once the server answers. Check it under Connection."))
            }
        }
        .task(id: server) {
            guard templatesServer != server, store.launchWorkEnabled, let read = try? await store.herdrTemplates(on: server),
                  !Task.isCancelled, store.theHerdrServer == server else { return }
            templates = read; templatesServer = server
        }
    }

    private func mainBotPicker(on server: HerdrServer) -> some View {
        let bots = store.herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }
        let selection = Binding<UUID?>(get: {
            store.herdrMainBot(on: server)?.id
        }, set: { id in
            if let bot = bots.first(where: { $0.id == id }) {
                store.setCanManageBots(bot, true)
            } else if id == nil {
                for bot in bots where store.createsHerdrBots(bot) { store.setCanManageBots(bot, false) }
            }
        })
        return SettingsSectionCard {
            SettingsControlRow(title: "Main bot", detail: "The bot that can create and manage other bots on \(server.name).") {
                Picker("Main bot", selection: selection) {
                    Text("None").tag(nil as UUID?)
                    ForEach(bots) { bot in Text(bot.name).tag(Optional(bot.id)) }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(maxWidth: 220, alignment: .trailing)
                .disabled(bots.isEmpty)
                .accessibilityLabel("Main bot")
            }
        }
    }

    /// Adding a server: where it runs as a few large options, then that place's fields, each on its own.
    private var addForm: some View {
        VStack(alignment: .leading, spacing: 18) {
            SettingBlock(title: "Where is the new server?", detail: "It replaces \(store.theHerdrServer.name): your bots move to it, and there is still one server.") {
                VStack(spacing: 8) {
                    ForEach([(HerdrServer.Kind.ssh, SetupCopy.herdrSSHTitle, WizardCopy.sshDetail), (.address, SetupCopy.herdrAddressTitle, WizardCopy.addressDetail)], id: \.0) { kind, title, detail in
                        OptionCard(symbol: kind.mark.symbol, colour: kind.mark.colour, title: title, detail: detail, selected: draft.kind == kind, select: { draft.kind = kind })
                    }
                    ReadyMadeServerNote()
                    TailscaleNote(text: TailscaleGuide.serverNote, button: TailscaleGuide.downloadTitle, url: TailscaleGuide.download)
                }
            }.disabled(adding)
            HerdrServerFields(draft: $draft, submit: add).disabled(adding).frame(maxWidth: AppleMetrics.column)
            HStack(spacing: 10) {
                Button("Connect and use it", action: add).buttonStyle(.appleProminent).controlSize(.large).disabled(adding || draft.problem != nil)
                if let offer = setupOffer, offer.draft == draft, !adding {
                    Button(WizardCopy.setUpServer) { connect(install: offer.server) }
                }
                if adding { ProgressView().controlSize(.small) }
                if let problem = draft.problem, addResult.isEmpty { Text(problem).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true) }
            }
            if adding, !addResult.isEmpty {
                StatusCard(kind: .working, title: addResult)
            } else if let offer = setupOffer, offer.draft == draft, !addFailed {
                StatusCard(kind: .info, title: WizardCopy.serverSetupTitle(offer.server.sshHost),
                           detail: WizardCopy.serverSetupDetail(port: offer.server.port))
            } else if !addResult.isEmpty {
                StatusCard(kind: addFailed ? .warning : .good, title: addFailed ? "Could not connect to it" : "Changed", detail: addResult)
            }
        }
    }

    private func add() { connect(install: nil) }

    private func connect(install server: HerdrServer?) {
        guard draft.problem == nil, !adding else { return }
        let draft = draft
        setupOffer = nil
        adding = true; addResult = server.map { WizardCopy.settingUpServer($0.sshHost) } ?? ""; addFailed = false
        Task {
            defer { adding = false }
            var warning: String?
            if let server {
                do {
                    warning = try await store.installHerdrWorkspace(server) { status in
                        if self.draft == draft { addResult = status }
                    }
                    if self.draft == draft { addResult = WizardCopy.checkingRemoteAIs }
                }
                catch {
                    if self.draft == draft { setupOffer = (draft, server); addFailed = true; addResult = error.localizedDescription }
                    return
                }
            }
            let result = await store.testSetupHerdr(draft, serverID: server?.id)
            guard self.draft == draft else { return }
            addResult = ""
            switch result {
            case .connected(let server, let key, _):
                // A new id replaces THE server (`AppStore.replaceTheHerdrServer`): never a second one.
                store.saveHerdrServer(server, token: key)
                addResult = ["Your bots now run on \(server.name).", warning].compactMap { $0 }.joined(separator: " "); self.draft = HerdrServerDraft(kind: draft.kind)
            case .sshLoginRequired(let server):
                if self.draft == draft && chosen == Self.addID { loginServer = server }
            case .sshSetupAvailable(let server, _):
                setupOffer = (draft, server); addResult = ""
            case .nothingHere(let port): addFailed = true; addResult = SetupCopy.herdrNothingHere(port: port) + " " + SetupCopy.herdrStartHelp
            case .failed(let line): addFailed = true; addResult = line
            }
        }
    }
}

/// One saved server's connection: its name typed beside its mark, where it is, its access key, Test, starter bots and Remove.
struct HerdrServerSection: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer; let canRemove: Bool
    /// Hands the templates a passed Test read to the picker below the list.
    let loaded: ([HerdrClient.Template]) -> Void
    @State private var name = ""; @State private var keyDraft = ServerKeyDraft(); @State private var result = ""; @State private var working = false
    @State private var failed = false
    @State private var confirmRemove = false
    @State private var loginServer: HerdrServer?
    @State private var loginTestKey: String?
    @State private var confirmRemoveKey = false
    @State private var showKey = false
    @State private var directAddress = ""
    @State private var transportMode = HerdrServer.TransportMode.auto
    /// The service was removed from this Mac just now: what that did stays on screen.
    @State private var localRemoval = false
    /// A server reached by address has no key until one is pasted: its field is open.
    private var keyMissing: Bool { server.kind == .address && store.herdrToken(for: server).isEmpty }
    private var activeTransport: HerdrActiveTransport? {
        store.herdrActiveTransports[server.id] ?? store.herdrTransportRouter.activeTransport(for: server.id)
    }

    static func transportBadge(active: HerdrActiveTransport?, server: HerdrServer) -> (label: String, isDirect: Bool)? {
        guard server.kind == .ssh else { return nil }
        if let active {
            return (active.badgeLabel, active.isDirectHTTPS)
        }
        switch server.transportMode {
        case .directHTTPS: return ("Direct HTTPS", true)
        case .sshTunnel: return ("SSH tunnel", false)
        case .auto: return server.effectiveDirectURL != nil ? ("Direct HTTPS", true) : ("SSH tunnel fallback", false)
        }
    }

    var body: some View {
        SettingsSectionCard {
            VStack(alignment: .leading, spacing: 14) {
                HStack(alignment: .center, spacing: 14) {
                    SymbolTile(symbol: server.kind.mark.symbol, colour: server.kind.mark.colour, size: 44)
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 8) {
                            TextField("Name", text: $name, prompt: Text("Name"))
                                .textFieldStyle(.plain)
                                .font(.title3.weight(.semibold))
                                .onSubmit(rename)
                                .accessibilityLabel("Server name")
                                .padding(.vertical, 4)
                                .padding(.horizontal, 8)
                                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                                .overlay { RoundedRectangle(cornerRadius: 7, style: .continuous).strokeBorder(AppColor.outline.opacity(0.45), lineWidth: 1) }
                                .frame(maxWidth: 280)
                            if let badge = Self.transportBadge(active: activeTransport, server: server) {
                                SettingsStatusPill(text: badge.label, dotColor: badge.isDirect ? AppColor.good : AppColor.caution)
                            }
                        }
                        if server.place != server.name {
                            Text(server.place)
                                .font(.callout)
                                .foregroundStyle(AppColor.secondaryText)
                                .textSelection(.enabled)
                                .padding(.leading, 2)
                        }
                    }
                    Spacer(minLength: 0)
                }
                Text(caption)
                    .font(.callout)
                    .foregroundStyle(AppColor.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 8) {
                    Button("Check connection") { test() }
                        .buttonStyle(.appleProminent)
                        .disabled(working)
                    Button("Add a bot for each AI") { addStarters() }
                        .buttonStyle(.appleSecondary)
                        .disabled(working)
                        .help("Adds one bot for each AI this server has that no bot here uses yet.")
                    if working { ProgressView().controlSize(.small) }
                    Spacer()
                    if canRemove {
                        Button("Remove…", role: .destructive) { confirmRemove = true }
                            .buttonStyle(.appleDestructive)
                            .disabled(working)
                    }
                }
                if working { StatusCard(kind: .working, title: "Checking \(server.name)…") }
                else if !result.isEmpty { StatusCard(kind: failed ? .warning : .good, title: result) }

                SettingsRowDivider()

                // The access key is found without typing on this Mac and over SSH, so few people ever see this field.
                QuietFold(title: "Advanced", isOpen: Binding(get: { showKey || keyMissing }, set: { showKey = $0 })) {
                    StandaloneField(title: SetupCopy.herdrAccessKeyLabel, text: Binding(get: { keyDraft.text }, set: { keyDraft.text = $0; result = "" }), prompt: tokenPrompt, secure: true)
                        .frame(maxWidth: AppleMetrics.column).disabled(working)
                    HStack(spacing: 8) {
                        Button("Test key") { test(staged: keyDraft.replacement) }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .disabled(working || keyDraft.replacement == nil)
                        Button("Save key") {
                            keyDraft.apply(to: server, store: store)
                            result = "Saved key."
                            failed = false
                        }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(working || keyDraft.replacement == nil)
                        if !store.keyStore.key(for: server.keyAccount).isEmpty {
                            Button("Remove saved key…", role: .destructive) { confirmRemoveKey = true }
                                .buttonStyle(.appleDestructive)
                                .controlSize(.small)
                                .disabled(working)
                                .confirmationDialog("Remove the saved key for \(server.name)?", isPresented: $confirmRemoveKey) {
                                    Button("Remove saved key", role: .destructive) {
                                        store.setHerdrToken("", for: server)
                                        keyDraft = ServerKeyDraft()
                                        result = "Removed saved key."
                                        failed = false
                                    }
                                }
                        }
                    }
                    if server.kind == .ssh {
                        VStack(alignment: .leading, spacing: 12) {
                            StandaloneField(title: "Direct HTTPS address",
                                            text: $directAddress,
                                            prompt: server.effectiveDirectURL?.absoluteString ?? "Optional, e.g. https://my-server.ts.net:8444",
                                            note: "Leave blank to auto-detect from the server or .ts.net address.",
                                            submit: saveTransport)
                                .frame(maxWidth: AppleMetrics.column).disabled(working)
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Transport").font(.callout.weight(.medium))
                                Picker("Transport", selection: $transportMode) {
                                    ForEach(HerdrServer.TransportMode.allCases, id: \.self) { mode in
                                        Text(mode.label).tag(mode)
                                    }
                                }
                                .labelsHidden()
                                .pickerStyle(.menu)
                                .disabled(working)
                            }
                            HStack(spacing: 10) {
                                Button("Save transport", action: saveTransport)
                                    .buttonStyle(.appleSecondary)
                                    .controlSize(.small)
                                    .disabled(working || !transportChanged || transportProblem != nil)
                                if let transportProblem {
                                    Text(transportProblem).font(.callout).foregroundStyle(.secondary)
                                }
                            }
                        }
                        .padding(.top, 8)
                    }
                    // What setting this Mac up installed can be taken away again here.
                    if server.kind == .local, store.localService.isPlaced || localRemoval { LocalServiceRemoval(shown: $localRemoval).padding(.top, 8) }
                }
            }
        }
        .onAppear { syncFields() }
        .onChange(of: server) { syncFields() }
        // The real app reads what the server can run when its connection shows, so "New bots run on" needs no Check first.
        .task(id: server) {
            if store.launchWorkEnabled, let read = try? await store.herdrTemplates(on: server), !Task.isCancelled {
                loaded(read)
            }
        }
        .sheet(item: $loginServer) { target in
            SSHLoginSheet(server: target) { signedIn in
                if signedIn.sshUser != server.sshUser { store.saveHerdrServer(signedIn, token: nil) }
                test(on: signedIn, staged: loginTestKey)
            }
        }
        .confirmationDialog("Remove \(server.name)?", isPresented: $confirmRemove) {
            Button("Remove", role: .destructive) { store.removeHerdrServer(server) }
        } message: { Text("Its bots stay and move to \(store.herdrServers.first { $0.id != server.id }?.name ?? "your other server"). Nothing on the server itself changes.") }
    }

    private var bots: Int { store.herdrBots(on: server).count }
    private var tokenPrompt: String {
        if !store.keyStore.key(for: server.keyAccount).isEmpty { return "Enter a replacement key" }
        return store.herdrToken(for: server).isEmpty ? (server.kind == .ssh ? "Found on the server when you check the connection" : "Paste it here") : "Found for you"
    }
    private var caption: String {
        let count = "\(bots == 1 ? "1 bot runs" : "\(bots) bots run") here."
        switch server.kind {
        case .local: return count
        case .ssh:
            if activeTransport?.isDirectHTTPS == true {
                return "Connected over direct HTTPS; SSH is kept as automatic fallback. \(count)"
            }
            return "Connected over SSH; \(AppConstants.name) keeps the connection open. \(count)"
        case .address: return "Reached by its address, a port you forwarded to this Mac. \(count)"
        }
    }

    private var normalizedDirectInput: String? {
        let trimmed = directAddress.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private var transportChanged: Bool {
        normalizedDirectInput != server.directAddress || transportMode != server.transportMode
    }

    private var transportProblem: String? {
        if let raw = normalizedDirectInput, HerdrServer.validatedDirectHTTPSURL(raw) == nil {
            return "Use an https:// address, for example https://my-server.ts.net:8444."
        }
        if transportMode == .directHTTPS,
           normalizedDirectInput == nil,
           HerdrServer.derivedDirectHTTPSURL(sshHost: server.sshHost) == nil {
            return "Direct HTTPS requires a direct HTTPS address or a .ts.net server."
        }
        return nil
    }

    private func syncFields() {
        name = server.name
        directAddress = server.directAddress ?? ""
        transportMode = server.transportMode
    }

    private func saveTransport() {
        guard transportProblem == nil else { return }
        var changed = server
        changed.directAddress = normalizedDirectInput.flatMap { HerdrServer.validatedDirectHTTPSURL($0)?.absoluteString }
        changed.transportMode = transportMode
        if changed != server {
            store.saveHerdrServer(changed, token: nil)
            result = "Saved transport settings."
            failed = false
        }
    }

    private func rename() {
        var changed = server; changed.name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if !changed.name.isEmpty, changed != server { store.saveHerdrServer(changed, token: nil) }
    }

    private func test(on target: HerdrServer? = nil, staged: String? = nil) {
        if target == nil && staged == nil { rename() }
        let server = target ?? self.server
        working = true; result = ""; failed = false
        Task {
            do {
                let tested = try await store.testHerdrServer(server, token: staged)
                if staged != nil {
                    result = "Replacement key works. Choose Save key to use it."
                } else {
                    if let found = tested.token { store.setHerdrToken(found, for: server) }
                    result = tested.line
                    loaded(try await store.herdrTemplates(on: server))
                }
            } catch {
                if server.kind == .ssh, HerdrTunnel.offersPassword(error) { loginTestKey = staged; loginServer = server }
                else { result = error.localizedDescription; failed = true }
            }
            working = false
        }
    }

    private func addStarters() {
        working = true; result = ""; failed = false
        Task {
            do {
                let added = try await store.addHerdrStarterBots(on: server)
                result = added.isEmpty ? "Every AI on this server already has a bot." : "Added \(added.joined(separator: " and ")). Find them in the sidebar."
            } catch { result = error.localizedDescription; failed = true }
            working = false
        }
    }
}

/// This Mac's own service, with the one thing a person can do to it here: stop it and remove what setting this Mac
/// up installed. It asks first, and afterwards says what it removed and what it kept, in the service's own sentences.
struct LocalServiceRemoval: View {
    @EnvironmentObject private var store: AppStore
    /// Stays true once something was removed, so the result is not taken off the screen with the program.
    @Binding var shown: Bool
    @State private var confirm = false
    @State private var working = false
    @State private var removal: HerdrLocalRemoval?
    @State private var failure: String?
    /// A render shows a finished removal without running one.
    var preset: HerdrLocalRemoval? = nil

    var body: some View {
        SettingBlock(title: SetupCopy.localServiceTitle, detail: SetupCopy.localServiceDetail) {
            VStack(alignment: .leading, spacing: 10) {
                if (preset ?? removal) == nil {
                    Button(SetupCopy.localRemove, role: .destructive) { confirm = true }
                        .buttonStyle(.appleDestructive)
                        .controlSize(.small)
                        .disabled(working)
                }
                if working { StatusCard(kind: .working, title: SetupCopy.localRemoving) }
                else if let removal = preset ?? removal {
                    StatusCard(kind: .good, title: SetupCopy.localRemoved, detail: (removal.did + removal.kept.map(SetupCopy.localKept)).joined(separator: "\n"))
                } else if let failure { StatusCard(kind: .warning, title: failure) }
            }.frame(maxWidth: AppleMetrics.column, alignment: .leading)
        }
        .confirmationDialog(SetupCopy.localRemoveQuestion, isPresented: $confirm) {
            Button(SetupCopy.localRemoveConfirm, role: .destructive, action: remove)
        } message: { Text(SetupCopy.localRemoveDetail) }
    }

    private func remove() {
        working = true; failure = nil; shown = true
        Task {
            do { removal = try await store.removeLocalService() } catch { failure = error.localizedDescription }
            working = false
        }
    }
}

/// Which agent program and model a Herdr bot runs, and a way to start it afresh. Both choices are used when the bot
/// next starts an agent; a running agent keeps what it started with until "Start a fresh agent". Nothing is shown as
/// a placeholder: "no choice" reads as the agent program new bots use and the first model the server offers for it
/// (which is what the bot's next agent is started on), and the running agent's own model is named beside it.
struct HerdrAgentControls: View {
    struct Preset {
        let templates: [HerdrClient.Template]
        let models: [HerdrClient.Template.Model]
        let helper: HerdrClient.BotAgentSettings
    }
    let bot: Bot
    private let preset: Preset?

    init(bot: Bot, preset: Preset? = nil) {
        self.bot = bot
        self.preset = preset
    }

    nonisolated static let terminalModelSwitchPrograms: Set<String> = [
        "Claude Code", "Codex", "Antigravity", "Antigravity CLI"
    ]

    nonisolated static func supportsLiveModelSwitch(_ modelAgent: String?) -> Bool {
        guard let modelAgent else { return false }
        return modelAgent == "OpenCode" || terminalModelSwitchPrograms.contains(modelAgent)
    }

    nonisolated static func supportsTerminalModelPicker(_ modelAgent: String?) -> Bool {
        guard let modelAgent else { return false }
        return terminalModelSwitchPrograms.contains(modelAgent)
    }

    /// What a model change means for a session without a terminal, where no model command can be typed.
    nonisolated static func renewNote(model: String?) -> String {
        "\(model ?? "The new choice") is saved. This session runs without a terminal, so the change takes effect when the session renews: with your next message, once it is idle."
    }

    /// What renewing `session` came to, from a reading taken after the choice was applied (nil: it could not be read).
    /// Only a session that is still running waits for the next message; one nobody had written to is replaced at once.
    nonisolated static func renewedNote(model: String?, session: HerdrClient.AgentRef, core: String, after: HerdrAgentReading?) -> String {
        let choice = model ?? "The new choice"
        guard let after else { return "\(choice) is saved, but the running session couldn’t be checked." }
        if after.session == session, after.core == core { return renewNote(model: model) }
        return after.session == nil ? "\(choice) is saved. No session is running now; one starts with your next message."
            : "\(choice) is saved. A new session has replaced the earlier one."
    }

    nonisolated static func restartNote(closed: Bool, starting: Bool) -> String {
        HerdrAgentControlsBody.restartNote(closed: closed, starting: starting)
    }

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrAgentControlsBody(store: relay.store, bot: bot, preset: preset)
                .disabled(relay.store.herdrPolling.botBox(for: bot.id).recoveringVaultSession)
        }
    }
}

private struct HerdrAgentControlsBody: View {
    let store: AppStore
    let bot: Bot
    @State private var template = ""; @State private var model = ""
    @State private var templates: [HerdrClient.Template]; @State private var models: [HerdrClient.Template.Model]
    @State private var note = ""; @State private var loaded = false
    private var restarting: Bool { store.herdrPolling.botBox(for: bot.id).restartingSession }
    @State private var showAdvanced = false
    @Environment(\.inspectorStartsAdvanced) private var renderOpen
    @State private var modelListError: String?
    @State private var modelListRequest: UUID?
    @State private var templateError: String?
    @State private var listed: Bool
    @State private var switchTarget: HerdrPickerTarget?
    @State private var switching = false
    @State private var confirmFresh = false
    private let preset: HerdrAgentControls.Preset?
    private struct CatalogRequest: Equatable {
        let botID: UUID
        let server: HerdrServer
        let revision: Int
    }
    @State private var catalogServer: HerdrServer?

    init(store: AppStore, bot: Bot, preset: HerdrAgentControls.Preset? = nil) {
        self.store = store
        self.bot = bot
        self.preset = preset
        _templates = State(initialValue: preset?.templates ?? [])
        _models = State(initialValue: preset?.models ?? [])
        _listed = State(initialValue: preset != nil)
    }

    private var shared: String? { store.defaults.string(forKey: HerdrBackend.templateKey) }
    /// The template this bot would start from now: its own, else the one for new bots, else the first available.
    private var effective: HerdrClient.Template? { HerdrAgentReading.template(own: template, shared: shared, in: templates).template }

    private var selectedModel: HerdrClient.Template.Model? {
        HerdrEffortOptions.selected(program: effective?.modelAgent ?? effective?.programName, model: model, offered: models)
    }

    private var effortOptions: HerdrEffortOptions {
        HerdrEffortOptions(models: [selectedModel].compactMap { $0 })
    }

    /// What "no choice of its own" means here: the agent program new bots use, else the server's first.
    private var defaultTemplate: HerdrClient.Template? { HerdrAgentReading.template(own: nil, shared: shared, in: templates).template }

    var body: some View {
        let server = store.herdrServer(for: bot), reading = store.herdrPolling.botBox(for: bot.id).reading
        VStack(alignment: .leading, spacing: 16) {
            VStack(alignment: .leading, spacing: 8) {
                GroupHeading(title: "Bot model", detail: templateError ?? (listed ? (templates.isEmpty ? "This server has no AI set up yet." : nil) : "Checking…"))
                HerdrTemplatePicker(selection: Binding(get: { template }, set: chooseTemplate),
                                    templates: templates.filter { bot.canSwitch(to: $0) },
                                    defaultName: bot.requiresToolReview == true || bot.documentReadOnly || bot.sessionCapCents != nil ? nil : defaultTemplate?.name, defaultNote: "Default", inInspector: true)
                    .disabled(!loaded)
                    .accessibilityElement(children: .contain).accessibilityLabel("AI program")
                if server == store.theHerdrServer {
                    SettingsPaneButton(title: "Manage AIs…", destination: .serverAIs(server))
                }
                if let effective, effective.takesModel {
                    HerdrModelPicker(model: Binding(get: { model }, set: chooseModel),
                                     program: effective.modelAgent ?? effective.programName, models: models)
                        .tint(Color(nsColor: .secondaryLabelColor))
                        .disabled(switching)
                    if effortOptions.isAvailable {
                        HerdrBotEffortPicker(store: store, bot: bot, server: server,
                                             options: effortOptions, preset: preset?.helper)
                            .id("\(bot.id)-\(server.id)")
                    }
                    if let modelListError {
                        Text(modelListError).font(.callout).foregroundStyle(.secondary)
                        Button("Reload models") { Task { await loadModels() } }
                    }
                } else if listed, effective != nil {
                    Text(HerdrAgentReading.programPicks).font(.callout).foregroundStyle(.secondary)
                }
                if let running = reading?.runningLine {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(running)
                        if let pending = reading?.pendingLine {
                            Text(pending)
                            Text("Bot messages and scheduled check-ins use the existing session while it is running.")
                        }
                    }
                    .font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                }
            }
            if !note.isEmpty { Text(note).font(.callout).textSelection(.enabled) }
            HerdrSessionUsageBlock(usageEntry: store.usageEntry(for: bot))
            SummarizeBotButton(bot: bot, disabled: restarting || switching)
            if !bot.documentReadOnly {
                Divider()
                HerdrHelperModelSection(bot: bot, server: server, templates: templates, preset: preset?.helper, botModel: selectedModel)
                    .id("\(bot.id)-\(server.id)")
            }
            Divider()
            // phase 2: remove — the per-bot Server block ("Move to another server…"): one server, nothing to move to.
            // What few people change: both are on for every bot.
            QuietFold(title: "Advanced", isOpen: Binding(get: { showAdvanced || renderOpen }, set: { showAdvanced = $0 })) {
                VStack(alignment: .leading, spacing: 18) {
                    if reading?.session != nil, reading?.activeTemplate == effective?.name,
                       HerdrAgentControls.supportsLiveModelSwitch(effective?.modelAgent),
                       reading?.pendingLine != nil || reading?.running == .unknown || !note.isEmpty && reading?.confirmed != true {
                        Button(reading?.hasTerminal == false ? "Renew the session with this model" : "Switch the running session now…") { Task { await switchCurrentModel() } }
                            .disabled(switching || store.isAnswering(bot))
                    }
                    SettingBlock(title: "New conversation", detail: GrokHandoffCopy.newConversation(bot.name, readsHistory: store.grokHandoffIsOn(for: bot))) {
                        Button(HerdrAgentReading.startFresh) { confirmFresh = true }
                            .disabled(restarting || switching || store.isAnswering(bot)
                                || store.herdrPolling.botBox(for: bot.id).chatSummary == .preparing)
                    }
                    // It is started when its chat opens, so the first message does not wait for it.
                    let ahead = store.herdrStartsAhead(for: bot)
                    SettingSwitch(title: "Keep \(bot.name) ready", detail: AppStore.keepsReadyCaption(bot: bot.name, program: effective?.modelAgent ?? effective?.programName, available: ahead),
                                  isOn: Binding(get: { ahead && store.herdrKeepsReady(bot) }, set: { store.setHerdrKeepsReady($0, for: bot) }))
                        .disabled(!ahead)
                }
            }
        }
        .confirmationDialog("Start a new conversation for \(bot.name)?", isPresented: $confirmFresh) {
            Button(HerdrAgentReading.startFresh, role: .destructive) { restart() }
        }
        .sheet(item: $switchTarget, onDismiss: { Task { await store.refreshHerdrAgentReading(for: bot) } }) { target in
            HerdrTerminalSheet(bot: bot, agent: target.agent, target: target) {
                note = "Switched to \(target.record.label) in this conversation."
            }
        }
        .onChange(of: store.defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id)) ?? "") { _, saved in
            guard loaded, template != saved else { return }
            template = saved
            models = []
            Task { await loadModels() }
        }
        .onChange(of: store.herdrModel(for: bot)) { _, saved in model = saved }
        .task(id: CatalogRequest(botID: bot.id, server: server, revision: store.serverAIRevision)) {
            template = store.defaults.string(forKey: HerdrBackend.botTemplateKey(bot.id)) ?? ""; model = store.herdrModel(for: bot)
            loaded = true
            guard preset == nil else { return }
            if catalogServer != server {
                catalogServer = server
                templates = []; models = []
                listed = false; templateError = nil; modelListError = nil
            }
            await loadTemplates(on: server)
            guard !Task.isCancelled, store.herdrServer(for: bot) == server else { return }
            await loadModels()
            guard !Task.isCancelled, store.herdrServer(for: bot) == server else { return }
            await store.refreshHerdrAgentReading(for: bot)
        }
    }

    private func chooseTemplate(_ value: String) {
        guard loaded, template != value else { return }
        if bot.requiresToolReview == true {
            guard let target = templates.first(where: { $0.name == value }), bot.canSwitch(to: target) else {
                note = "Choose a runtime that supports this bot’s per-tool approval."
                return
            }
        }
        template = value
        models = []
        model = HerdrModelChoice.recommended
        store.setHerdrTemplate(value, for: bot)
        store.setHerdrModel(model, for: bot)
        let server = store.herdrServer(for: bot)
        Task {
            await loadModels()
            if modelListError == nil {
                await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: effortOptions)
            }
            await applyChoice()
        }
    }

    private func chooseModel(_ value: String) {
        guard loaded, value != model else { return }
        model = value
        store.setHerdrModel(value, for: bot)
        let server = store.herdrServer(for: bot)
        let canCheckEffort = modelListError == nil
        let nextOptions = effortOptions
        Task {
            if canCheckEffort {
                await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: nextOptions)
            }
            await applyChoice()
        }
    }

    private func loadTemplates(on server: HerdrServer) async {
        guard !Task.isCancelled, store.herdrServer(for: bot) == server else { return }
        do {
            let available = try await store.herdrTemplates(on: server)
            guard !Task.isCancelled, store.herdrServer(for: bot) == server else { return }
            templates = available; templateError = nil; listed = true
        } catch {
            guard !Task.isCancelled, store.herdrServer(for: bot) == server else { return }
            templates = []; templateError = error.localizedDescription; listed = false
        }
    }

    private func loadModels() async {
        let request = UUID()
        modelListRequest = request
        modelListError = nil
        guard let selected = effective, selected.takesModel else { models = []; return }
        let server = store.herdrServer(for: bot)
        let offered: [HerdrClient.Template.Model]
        let problem: String?
        do {
            offered = try await store.herdrClient(for: server).models(for: selected)
            problem = nil
        } catch {
            offered = selected.models ?? []
            problem = error.localizedDescription
        }
        guard !Task.isCancelled, modelListRequest == request, selected.name == effective?.name,
              server == store.herdrServer(for: bot) else { return }
        models = offered
        modelListError = problem
    }

    /// The agent program or model was changed. An agent that was started ahead of time and has not been written to
    /// yet is replaced by one that starts as now chosen, so the choice applies at once for a bot nobody has written
    /// to; an agent that holds a conversation keeps running until "Start a fresh agent".
    private func applyChoice() async {
        if store.launchWorkEnabled { await store.herdrChoiceChanged(for: bot) }
        await store.refreshHerdrAgentReading(for: bot)
    }

    private func switchCurrentModel() async {
        guard !switching else { return }
        switching = true
        defer { switching = false }
        note = ""
        let server = store.herdrServer(for: bot), choice = store.herdrModel(for: bot)
        guard let reading = await store.refreshHerdrAgentReading(for: bot, requireFresh: true) else {
            note = "Couldn’t check the running session. Your model choice is saved for the next launch."
            return
        }
        guard choice == store.herdrModel(for: bot), server == store.herdrServer(for: bot) else { return }
        guard let session = reading.session, let core = reading.core else { await applyChoice(); return }
        guard let runtime = reading.runtime, reading.activeTemplate == runtime.name else {
            note = "The selected AI will answer your next message."
            return
        }
        do {
            if runtime.modelAgent == "OpenCode" {
                let client = try store.herdrClient(for: server)
                let state = try await client.selectModel(reading.model?.id, for: session, core: core)
                if let id = state.effective {
                    let label = models.first { $0.id == id }?.label ?? id
                    store.rememberModel(.init(server: server.id, core: core, address: session.address, created: session.createdMs, id: id, label: label), for: bot)
                    note = "Switched to \(label) in this conversation."
                }
                await store.refreshHerdrAgentReading(for: bot)
            } else if !reading.hasTerminal {
                // The next message ends the idle session, starts one on the saved choice and carries the chat over
                // (`prepareDirectModel`). A session nobody has written to yet is replaced at once.
                store.markModelSwitch(bot)
                await applyChoice()
                let after = await store.refreshHerdrAgentReading(for: bot, requireFresh: true)
                guard choice == store.herdrModel(for: bot), server == store.herdrServer(for: bot) else { return }
                note = HerdrAgentControls.renewedNote(model: reading.model.map(HerdrAgentReading.name), session: session, core: core, after: after)
            } else if let program = runtime.modelAgent, HerdrAgentControls.supportsTerminalModelPicker(program), let selected = reading.model {
                let record = HerdrModelConfirmation(server: server.id, core: core, address: session.address, created: session.createdMs, id: selected.id, label: HerdrAgentReading.name(selected))
                switchTarget = HerdrPickerTarget(record: record, agent: session, program: program)
            } else { note = "This agent program applies the selected model on its next launch." }
        } catch { note = error.localizedDescription }
    }

    private func restart() {
        let box = store.herdrPolling.botBox(for: bot.id)
        guard !box.restartingSession, !box.recoveringVaultSession, box.chatSummary != .preparing else { return }
        box.restartingSession = true
        note = ""
        Task {
            do {
                let closed = try await store.restartHerdrAgent(for: bot)
                // "Empty context" is what was asked for: a chat noted for the bot's next agent is not handed over.
                store.setHerdrCarryOver(nil, for: bot)
                store.clearModelSwitch(bot.id)
                store.clearAutoSwitch(bot.id)
                // With "Keep its agent ready" on, the fresh agent starts now instead of with the next message.
                let starting = store.launchWorkEnabled && store.warmHerdrAgent(for: bot) != nil
                note = Self.restartNote(closed: closed, starting: starting)
            } catch { note = error.localizedDescription }
            await store.refreshHerdrAgentReading(for: bot)
            box.restartingSession = false
        }
    }

    nonisolated static func restartNote(closed: Bool, starting: Bool) -> String {
        switch (closed, starting) {
        case (true, true): "Done. It is starting fresh now."
        case (true, false): "Done. It starts fresh with your next message."
        case (false, true): "It was not running. It is starting now."
        case (false, false): "It was not running. It starts with your next message."
        }
    }
}

/// Overview's cards for a Herdr bot: the server its agent runs on, the role of a main bot, and the agent program and
/// model by the server's names for them (a press opens the Model tab, where both are chosen).
struct HerdrOverviewSection: View {
    let bot: Bot

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrOverviewSectionBody(store: relay.store, bot: bot)
        }
    }
}

private struct HerdrOverviewSectionBody: View {
    let store: AppStore
    let bot: Bot
    var body: some View {
        let server = store.herdrServer(for: bot)
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 12) {
                SymbolTile(symbol: server.kind.mark.symbol, colour: server.kind.mark.colour, size: 32)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Runs on \(server.name)").font(.headline)
                    if server.place != server.name { Text(server.place).font(.callout).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle) }
                }.frame(minHeight: 32)
            }.inspectorCard()
            if store.createsHerdrBots(bot) {
                HStack(alignment: .top, spacing: 12) {
                    SymbolTile(symbol: "star.fill", colour: AppColor.clay, size: 32)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Main bot").font(.headline)
                        Text("It can set up other bots, and other bots ask it.").font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                }.inspectorCard()
            }
            if let reading = store.herdrPolling.botBox(for: bot.id).reading {
                Button { store.infoTab = .model } label: {
                    HStack(alignment: .top, spacing: 8) {
                        fact(reading.changesProgram ? "Next AI" : "AI", reading.runtime?.label ?? "None set up", isDefault: reading.runtime != nil && !reading.runtimeIsOwn, symbol: "terminal.fill", colour: AppColor.olive)
                        if let label = reading.confirmedModelLabel {
                            fact("Active model", label, isDefault: false, symbol: "cpu.fill", colour: AppColor.plum)
                        } else {
                            fact("Model", reading.model.map(HerdrAgentReading.name) ?? HerdrAgentReading.programPicks, isDefault: reading.model != nil && !reading.modelIsOwn, symbol: "cpu.fill", colour: AppColor.plum)
                        }
                    }
                }.buttonStyle(.plain).help("Change them under Model").accessibilityLabel(reading.summary).accessibilityHint("Opens Model")
                if let running = reading.runningLine, reading.pendingLine != nil || reading.running == .unstated || reading.running == .unknown {
                    StatusCard(kind: .info, title: running, detail: reading.pendingLine, inInspector: true)
                } else if reading.confirmedModelLabel == nil, case .model(_, let label) = reading.running {
                    Text("Running on \(label) now.").font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        // Only the real app reads on its own; a preview or test store shows what it was given.
        .task(id: bot.id) { if store.launchWorkEnabled { await store.refreshHerdrAgentReading(for: bot) } }
    }

    /// One fact as a tile: what it is, its value in full by the server's name, and "Default" when the bot did not choose it.
    private func fact(_ title: String, _ value: String, isDefault: Bool, symbol: String, colour: Color) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                SymbolTile(symbol: symbol, colour: colour, size: 20)
                Text(title).font(.caption.weight(.medium)).foregroundStyle(.secondary)
            }
            Text(value).font(.system(size: 13, weight: .semibold)).fixedSize(horizontal: false, vertical: true).multilineTextAlignment(.leading)
            if isDefault { Text("Default").font(.caption).foregroundStyle(.secondary) }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading).inspectorCard(padding: 10)
    }
}

/// The agent programs the bridge reported as a gallery, plus the saved choice when it is not among them (not loaded
/// yet, or removed). `selection` empty means no choice of its own: the tile of `defaultName` is the chosen one and
/// says so (`defaultNote`), and pressing it goes back to no choice.
struct HerdrTemplatePicker: View {
    @Binding var selection: String
    let templates: [HerdrClient.Template]
    /// The template an empty selection resolves to; nil when the server's list is not read yet.
    let defaultName: String?
    let defaultNote: String
    var inInspector = false

    var body: some View {
        let unlisted = !selection.isEmpty && !templates.contains(where: { $0.name == selection }) ? [NamedChoice(id: selection, name: selection, note: templates.isEmpty ? nil : "No longer offered")] : []
        let labels = HerdrProgramName.labels(for: templates)
        let choices = templates.map { NamedChoice(id: $0.name, name: labels[$0.name] ?? $0.label, note: $0.name == defaultName ? defaultNote : nil) } + unlisted
        if !choices.isEmpty {
            if inInspector {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(choices) { choice in
                        let selected = isSelected(choice)
                        Button { select(choice) } label: {
                            HStack(spacing: 8) {
                                Text(choice.name).font(.body.weight(.medium))
                                if let note = choice.note, !note.isEmpty {
                                    Text(note).font(.caption).foregroundStyle(.secondary)
                                }
                                Spacer(minLength: 4)
                                if selected {
                                    Image(systemName: "checkmark").font(.body.weight(.semibold)).accessibilityHidden(true)
                                }
                            }
                            .foregroundStyle(.primary).multilineTextAlignment(.leading)
                            .fixedSize(horizontal: false, vertical: true)
                            .inspectorCard(padding: 8, selected: selected).contentShape(Rectangle())
                        }
                        .buttonStyle(.plain).accessibilityLabel(name(choice))
                        .accessibilityAddTraits(selected ? .isSelected : [])
                    }
                }
            } else {
                TileGallery(items: choices, minimum: 150, isSelected: isSelected, name: name, select: select) { choice in
                    if let template = templates.first(where: { $0.name == choice.id }), let detail = template.programDetail,
                       choice.name == template.pickerLabel {
                        VStack(alignment: .leading, spacing: 0) {
                            NameTile(name: template.label, note: choice.note)
                            Text(detail).font(.caption).fixedSize(horizontal: false, vertical: true)
                        }
                    } else {
                        NameTile(name: choice.name, note: choice.note)
                    }
                }
            }
            // The chosen program's own sentence when it is in beta.
            HerdrProgramNote(note: templates.first(where: { $0.name == (selection.isEmpty ? defaultName : selection) })?.note)
        }
    }

    private func isSelected(_ choice: NamedChoice) -> Bool {
        choice.id == (selection.isEmpty ? defaultName : selection)
    }

    private func name(_ choice: NamedChoice) -> String {
        [choice.name, choice.note].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: ", ")
    }

    private func select(_ choice: NamedChoice) {
        selection = choice.id == defaultName ? "" : choice.id
    }
}


/// The empty legacy choice follows the first server model. Recommended follows the selected agent.
struct HerdrModelPicker: View {
    @Binding var model: String
    let program: String?
    let models: [HerdrClient.Template.Model]
    @State private var query = ""
    @State private var typedID = ""
    @State private var enteringID = false

    var body: some View {
        let normalized = HerdrAgentReading.normalizedModels(models, program: program)
        let suggestion = HerdrModelChoice.suggested(program: program, offered: normalized)
        let recommended = suggestion.map { "Recommended · " + HerdrAgentReading.name($0) } ?? "Recommended · agent default"
        let visible = normalized.filter { query.isEmpty || $0.id.localizedCaseInsensitiveContains(query) || ($0.label ?? "").localizedCaseInsensitiveContains(query) || $0.id == model }
        VStack(alignment: .leading) {
            if normalized.count > 12 {
                TextField("Find a provider or model", text: $query)
            }
            Picker("Model", selection: $model) {
                Text(recommended).tag(HerdrModelChoice.recommended)
                if model.isEmpty { Text("Server default").tag("") }
                if !model.isEmpty, model != HerdrModelChoice.recommended, !normalized.contains(where: { $0.id == model }) {
                    Text(model + " · unlisted").tag(model)
                }
                ForEach(visible, id: \.id) { item in
                    Text(program == "OpenCode" ? item.id : HerdrAgentReading.name(item)).tag(item.id)
                }
            }.labelsHidden().accessibilityLabel("Model").pickerStyle(.menu)
            if program?.caseInsensitiveCompare("OpenCode") == .orderedSame {
                DisclosureGroup("Enter a provider/model ID", isExpanded: $enteringID) {
                    HStack {
                        TextField("provider/model", text: $typedID)
                        Button("Use ID") {
                            if let id = HerdrModelChoice.apiModelID(typedID) {
                                model = id
                                enteringID = false
                            }
                        }.disabled(HerdrModelChoice.apiModelID(typedID) == nil)
                    }
                }
            }
        }
    }
}

/// Isolated leaf view subscribed to `BotUsageEntry` so live token/cost poll ticks update
/// the bot settings Session usage readout without `AppStore.objectWillChange`.
private struct HerdrSessionUsageBlock: View {
    @ObservedObject var usageEntry: BotUsageEntry

    var body: some View {
        if let usage = usageEntry.usage {
            SettingBlock(title: "Session usage", detail: usage.opencodeCostUsd == nil ? "Reported by Codex after each model call." : "OpenCode uses the endpoint’s price when available and can estimate from model rates.") {
                if let context = usage.contextTokens, let percent = usage.contextPercent, let window = usage.windowTokens {
                    LabeledContent("Context", value: "\(context.formatted()) of \(window.formatted()) tokens (\(percent)%)")
                } else if let context = usage.contextTokens {
                    LabeledContent("Last model call", value: "\(context.formatted()) tokens")
                }
                if usage.opencodeCostUsd != nil {
                    LabeledContent("Estimated session cost", value: usage.estimatedCost ?? "No priced usage reported")
                }
                LabeledContent("Conversation total", value: "\(usage.totalTokens.formatted()) tokens")
            }
        }
    }
}
