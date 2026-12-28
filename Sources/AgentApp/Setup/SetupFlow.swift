import Foundation

/// What the Herdr screen's Test found: a server that answers (with the access key Test used, when it was typed or
/// read from the server, and what it can run), nothing on this Mac's port, or one plain line.
enum HerdrSetupOutcome: Equatable, Sendable {
    case connected(server: HerdrServer, key: String?, offer: HerdrOffer)
    case sshLoginRequired(HerdrServer)
    case sshSetupAvailable(HerdrServer, HerdrSetupProblem)
    case nothingHere(port: Int)
    case failed(String)
}

/// A bot that is already on the server the wizard is setting up: it can stay or become the main bot, its name is
/// taken, and its agent program needs no second bot. `template` nil: it starts from the server's first.
struct HerdrSetupBot: Equatable, Identifiable, Sendable { let id: UUID; let name: String; let isMain: Bool; var template: String? = nil; var needsFirstConnection = false; var look: AvatarLook? = nil }

/// The wizard's main bot until its last button: an existing bot that stays or becomes the main bot (`keep`), or a new
/// one with a name, an avatar, optional instructions, and the agent program and model it starts on. `model` empty is
/// the program's default, the first model the server offers for it.
struct HerdrMainBotDraft: Equatable {
    /// The look a new main bot starts with is derived from this, unless a bot on the server has it; the avatar shown is
    /// the avatar created.
    static let avatarSeed = "main-bot"
    var allowHelpers = false
    var keep: UUID?
    var name = WizardCopy.suggestedName
    var instructions = ""
    var avatar = AvatarChoice.unpicked
    var template = "", model = HerdrModelChoice.recommended

    var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    /// Called when a server was read: its main bot is offered to stay, and the program and model fall back to the
    /// server's first when the ones chosen before are not offered there.
    mutating func begin(offer: HerdrOffer, bots: [HerdrSetupBot]) {
        keep = bots.first(where: \.isMain)?.id
        if case .unpicked = avatar {
            let mark = UnusedAvatar.mark(besides: bots.compactMap(\.look), seed: Self.avatarSeed, preferred: GrokDefaultLook.mark(for: Self.avatarSeed))
            avatar = .mark(shape: mark.shape, colour: mark.colour)
        }
        if offer.program(template) == nil {
            model = template.isEmpty ? HerdrModelChoice.recommended : ""
            template = offer.programs.first?.template ?? ""
        }
        if let program = offer.program(template), program.deferredModelList == nil, !model.isEmpty, model != HerdrModelChoice.recommended,
           !program.models.contains(where: { $0.id == model }),
           !(program.starterName == "opencode" && HerdrModelChoice.apiModelID(model) != nil) {
            model = ""
        }
    }
}

/// The setup window's steps as a pure state machine: where bots run (`welcome`), Connect (`herdr`), the server's AIs
/// (`ais`: install, add and sign in each), the main bot (`mainBot`) and the optional bots (`moreBots`). No step writes anything: the last button
/// creates everything at once (`AppStore.commitSetupWizard`) and the window closes on the main bot's chat, so closing
/// it earlier leaves nothing behind. Only the browser (`browser`) is offered after that button, when the bots exist and
/// already work: it is the server's own setup, and nobody waits for it. A server that was set up before starts at the main bot.
struct SetupFlow: Equatable {
    enum Step: String, CaseIterable, Equatable {
        /// `welcome` is only for an install that already has its server; a first run opens on `herdr` with This Mac.
        case welcome, herdr, ais, mainBot, moreBots, projects, browser

        /// The two steps everyone goes through, shown at the top of the window. The bot's own screen, more bots and
        /// projects are only shown to a person who asks for them (or whose server already has bots).
        static let coreSteps: [Step] = [.herdr, .ais]

        /// Whether this step can be skipped without blocking setup completion.
        var isOptional: Bool { self == .moreBots || self == .projects || self == .browser }
    }

    enum StepProgressState: Equatable {
        case completed, current, upcoming
    }

    enum Action: Equatable {
        /// Where it runs was chosen (This Mac, or a server instead of it); Connect's Test finished (`bots`: the bots already on that server);
        /// Continue was pressed on Connect or on the main bot.
        case pickHerdr(HerdrServer.Kind), pickManagedCloud, switchManagedCloudToLocal, herdrTest(HerdrSetupOutcome, bots: [HerdrSetupBot] = []), advance
        case back
        /// This Mac is being set up, or no longer (`nil`); what the service on this Mac says about it.
        case localSetup(HerdrLocalSetup?), localReport(HerdrLocalReport?)
        /// Managed cloud 1-click provisioning phase (nil when not on the managed cloud path).
        case managedCloud(ManagedHosting.ProvisioningState?)
        /// What "Your AIs" read from the server (`nil`: it reads again), or one row of it changing.
        case aiRows([HerdrAIRow]?), aiRow(HerdrAIRow), aiOfferRefreshFailed
    }

    /// A first run opens on This Mac. "Use a server instead" is one step further, so Back leads to This Mac again.
    private(set) var step: Step = .herdr
    private(set) var history: [Step] = []
    /// Where bots run (This Mac unless the person picks a server).
    var place = HerdrServer.Kind.local
    /// True when the person selected the 1-click Managed Cloud workspace path instead of This Mac.
    var managedCloudSelected = false
    /// Current provisioning state for the 1-click Managed Cloud path on Step 2.
    private(set) var managedCloudState: ManagedHosting.ProvisioningState?

    mutating func loadedModels(_ models: [HerdrClient.Template.Model], for template: HerdrClient.Template) {
        guard case .connected(let server, let key, var offer) = herdrOutcome,
              let index = offer.programs.firstIndex(where: { $0.deferredModelList == template }) else { return }
        offer.programs[index].models = models
        offer.programs[index].deferredModelList = nil
        herdrOutcome = .connected(server: server, key: key, offer: offer)
    }

    mutating func selectMainProgram(_ program: HerdrProgram) {
        guard mainPrograms.contains(where: { $0.template == program.template }) else { return }
        explicitlySelectedMainProgram = true
        guard mainBot.template != program.template else { return }
        mainBot.template = program.template
        mainBot.model = HerdrModelChoice.recommended
    }

    /// The Herdr screen's fields, its last Test and the fields that Test ran with: a result counts while they are unchanged.
    var herdr = HerdrServerDraft()
    private(set) var herdrOutcome: HerdrSetupOutcome?
    private(set) var herdrTested: HerdrServerDraft?
    /// The bots already on the tested server.
    private(set) var herdrBots: [HerdrSetupBot] = []
    /// This Mac only. Nothing answers here: getting it ready is offered, under way, or stopped with the reason.
    private(set) var localSetup: HerdrLocalSetup?
    /// This Mac only: the port the window first looked at, when it led somewhere else and another was taken.
    var localMovedFrom: Int?
    /// This Mac only: setting it up also answers, for the person, what an AI asks the first time. On unless they turn it off.
    var localAnswers = true
    /// This Mac only: what its service says is installed, and which AI programs it did not find.
    private(set) var localReport: HerdrLocalReport?
    /// "Your AIs": each AI the server knows and how it stands; nil while it is read.
    private(set) var aiRows: [HerdrAIRow]?
    private(set) var aiOfferNeedsRefresh = false
    private var aiSessionServer: HerdrServer?
    private var aiSessionWorkspaceRoot: String?
    private var codexPreparation = HerdrCodexPreparation()
    private var explicitlySelectedMainProgram = false
    var mainBot = HerdrMainBotDraft()
    /// Templates ticked on "More bots"; none to begin with, so nothing is added unasked.
    var moreBots: Set<String> = []
    /// The projects on other servers chosen for the main bot on "Where are your projects?"; none to begin with.
    var mainProjects: [HerdrBotProject] = []

    /// A Herdr server that is already set up: Connect is skipped and the window opens on the main bot, which waits for
    /// what the server offers (`herdrTest`). Back leads to where bots run.
    init(saved server: HerdrServer) {
        herdr = HerdrServerDraft(server: server); place = server.kind
        step = .mainBot; history = [.welcome]
    }

    init() {}

    /// The server is already set up: the window opens on it, and one click connects.
    static var savedServer: SetupFlow { var flow = SetupFlow(); flow.step = .welcome; return flow }

    /// Consume the hint at test start, even if a draft edit makes the result stale.
    var showsResumeHint = false

    init(resuming route: HerdrServer.Kind) {
        apply(.pickHerdr(route))
        // This Mac needs nothing chosen or typed, so there is nothing to resume by hand.
        showsResumeHint = route != .local
    }

    mutating func connectToSaved(_ server: HerdrServer) {
        apply(.pickHerdr(server.kind))
        herdr = HerdrServerDraft(server: server)
    }

    /// Back exists on every step but the first.
    var canGoBack: Bool { !history.isEmpty }

    /// What Herdr's Test connected to, and what that server offers.
    var herdrServer: HerdrServer? { if case .connected(let server, _, _) = herdrOutcome { server } else { nil } }
    var herdrKey: String? { if case .connected(_, let key, _) = herdrOutcome { key } else { nil } }
    var herdrOffer: HerdrOffer? { if case .connected(_, _, let offer) = herdrOutcome { offer } else { nil } }
    var herdrFailure: String? {
        switch herdrOutcome {
        case .failed(let line): line
        case .sshSetupAvailable(let server, let problem) where herdrTested == herdr: problem.line(for: server)
        default: nil
        }
    }

    var sshSetupTarget: HerdrServer? {
        guard step == .herdr, herdr == herdrTested, case .sshSetupAvailable(let server, _) = herdrOutcome else { return nil }
        return server
    }
    /// The port nothing answered on, when this Mac has no Herdr running.
    var herdrNothingHere: Int? { if case .nothingHere(let port) = herdrOutcome { port } else { nil } }
    /// Test passed for the fields as they are now: Connect can be left. "Your AIs" gets the server its AIs.
    var herdrReady: Bool { herdrServer != nil && herdrTested == herdr }
    /// Test reached Herdr Core, but it has no agent program to start: a bot there could not answer.
    var herdrNoPrograms: Bool { herdrServer != nil && herdrOffer?.programs.isEmpty == true }
    /// The rows a bot can run on now, signed in first.
    var usableAIs: [HerdrAIRow] {
        let usable = (aiRows ?? []).filter { $0.usable && herdrOffer?.program($0.template ?? "") != nil }
        return usable.filter { $0.state == .signedIn } + usable.filter { $0.state != .signedIn }
    }
    /// "Your AIs" can be left: at least one AI is installed and signed in (or added where nothing can tell).
    var aiMutationWorking: Bool { aiRows?.contains { $0.state == .working || $0.isUpdating } == true }
    var assignmentAIRows: [HerdrAIRow] {
        guard herdrReady, !aiOfferNeedsRefresh, !aiMutationWorking else { return [] }
        return usableAIs
    }
    var aisReady: Bool { !assignmentAIRows.isEmpty }

    var grokDestination: GrokDestination? {
        guard step == .ais, aisReady, let server = herdrServer, var offer = herdrOffer else { return nil }
        let readyPrograms = usableAIs.compactMap { $0.template.flatMap(offer.program) }
        offer.programs = readyPrograms
        return GrokDestination(serverID: server.id, offer: offer, testedHost: server)
    }

    var mainPrograms: [HerdrProgram] {
        let templates = Set(assignmentAIRows.compactMap(\.template))
        return (herdrOffer?.programs ?? []).filter { templates.contains($0.template) }
    }

    private func assignmentProblem(for template: String) -> String? {
        guard herdrOffer?.program(template) != nil else { return WizardCopy.programMissing }
        guard !mainPrograms.contains(where: { $0.template == template }) else { return nil }
        return "Check the selected AI on the Your AIs step."
    }

    /// The wizard is still waiting for what a saved server offers.
    var readsSavedServer: Bool { step == .mainBot && herdrOutcome == nil }

    /// The bot that stays or becomes the main bot, when the person chose one of the server's.
    var keptMainBot: HerdrSetupBot? { mainBot.keep.flatMap { id in herdrBots.first { $0.id == id } } }
    var mainBotName: String { keptMainBot?.name ?? mainBot.trimmedName }
    /// One plain line for what the main bot still needs; nil when the step can be left.
    var mainBotProblem: String? {
        if let keptMainBot {
            return keptMainBot.needsFirstConnection ? assignmentProblem(for: mainBot.template) : nil
        }
        let name = mainBot.trimmedName
        if name.isEmpty { return WizardCopy.nameMissing }
        if herdrBots.contains(where: { $0.name.lowercased() == name.lowercased() }) { return WizardCopy.nameTaken(name) }
        return assignmentProblem(for: mainBot.template)
    }
    var mainBotReady: Bool { aisReady && mainBotProblem == nil }

    /// "More bots": one per agent program of the server that has no bot yet and is not the main bot's own.
    var moreChoices: [HerdrProgram] {
        guard let offer = herdrOffer else { return [] }
        let first = offer.programs.first?.template
        let main = keptMainBot.flatMap { $0.needsFirstConnection ? mainBot.template : ($0.template ?? first) } ?? mainBot.template
        let names = herdrBots.map { $0.name.lowercased() } + [mainBotName.lowercased()]
        let usable = Set(mainPrograms.map(\.template))
        return offer.others(than: main, taken: Set(herdrBots.compactMap { $0.template ?? first }), names: Set(names))
            .filter { usable.contains($0.template) }
    }
    /// The ticked programs, in the server's order.
    var moreChosen: [HerdrProgram] { moreChoices.filter { moreBots.contains($0.template) } }
    /// "Where are your projects?" is a step on a server whose workspace can add project servers. It is optional: its
    /// button is the wizard's last, whether or not anything was added.
    var offersProjects: Bool { herdrOffer?.projectServers == true }
    /// The step whose button creates the bots: the projects where they are offered; otherwise the optional bots, or
    /// the main bot when the server has no other program to offer.
    var isLastWizardStep: Bool {
        if offersProjects { return step == .projects }
        return step == .moreBots || (step == .mainBot && moreChoices.isEmpty)
    }
    /// How many steps the wizard has on this server, for the dots under its content.
    var stepCount: Int { 3 + (herdrOffer != nil && moreChoices.isEmpty ? 0 : 1) + (offersProjects ? 1 : 0) }
    /// Which of them is showing.
    var stepIndex: Int {
        switch step {
        case .welcome, .herdr: 0
        case .ais: 1
        case .mainBot: 2
        case .moreBots: 3
        case .projects, .browser: stepCount - 1
        }
    }

    /// Progress state for each of the core steps in the wizard's top step bar.
    func progressState(for candidate: Step) -> StepProgressState {
        guard let candidateIndex = Step.coreSteps.firstIndex(of: candidate) else {
            return step == candidate ? .current : .upcoming
        }
        if step.isOptional || step == .mainBot { return .completed }
        if candidateIndex < stepIndex { return .completed }
        if candidateIndex == stepIndex { return .current }
        return .upcoming
    }

    /// Whether the current step is optional and can be skipped cleanly.
    var canSkipStep: Bool { step.isOptional }

    /// Number of AIs currently usable for a bot, and how many of those have verified sign-in.
    var readyAICount: Int { assignmentAIRows.count }
    var signedInAICount: Int { assignmentAIRows.filter { $0.state == .signedIn }.count }

    /// Calm inline validation hint for Connect when the person has typed something incomplete or invalid,
    /// without nagging on an untouched blank field.
    var inlineConnectHint: String? {
        guard step == .herdr, !managedCloudSelected, !herdrReady, herdrFailure == nil, herdrNothingHere == nil, localSetup == nil else { return nil }
        guard let problem = herdr.problem else { return nil }
        switch herdr.kind {
        case .local:
            return problem
        case .ssh:
            let typed = herdr.sshDestination.trimmingCharacters(in: .whitespacesAndNewlines)
            return typed.isEmpty ? nil : problem
        case .address:
            let typed = herdr.address.trimmingCharacters(in: .whitespacesAndNewlines)
            let defaultAddress = HerdrServerDraft(kind: .address).address
            return (typed.isEmpty || typed == defaultAddress) ? nil : problem
        }
    }

    /// The short way from "Your AI" into the chat: the first bot with its suggested name on the AI that is ready. nil
    /// while no AI is ready, and on a server that already has bots, where the person says which one is the main bot.
    var quickStart: (bot: String, ai: String)? {
        guard step == .ais, herdrBots.isEmpty else { return nil }
        var next = self
        next.apply(.advance)
        guard next.step == .mainBot, next.mainBotReady, let offer = next.herdrOffer, let program = offer.program(next.mainBot.template) else { return nil }
        return (next.mainBotName, offer.label(program))
    }

    /// Skips an optional step (clearing any unsubmitted optional choices on that step) and advances if another step follows.
    mutating func skipOptionalStep() {
        switch step {
        case .moreBots:
            moreBots = []
            if offersProjects { go(.projects) }
        case .projects:
            mainProjects = []
        default:
            break
        }
    }

    /// The bots are saved: the browser is offered in the same window. There is no way back to what was just created.
    mutating func offerBrowser() {
        history = []
        step = .browser
    }

    mutating func apply(_ action: Action) {
        switch action {
        case .pickHerdr(let kind):
            managedCloudSelected = false; managedCloudState = nil
            place = kind; herdr = HerdrServerDraft(kind: kind); herdrOutcome = nil; herdrTested = nil
            localSetup = nil; localReport = nil; resetAISession(); localMovedFrom = nil
            enterConnect(thisMac: kind == .local)
        case .pickManagedCloud:
            managedCloudSelected = true
            managedCloudState = ManagedHosting.defaultProvisioningState
            herdrOutcome = nil; herdrTested = nil
            localSetup = nil; localReport = nil; resetAISession(); localMovedFrom = nil
            enterConnect(thisMac: false)
        case .switchManagedCloudToLocal:
            managedCloudSelected = false; managedCloudState = nil
            place = .local; herdr = HerdrServerDraft(kind: .local); herdrOutcome = nil; herdrTested = nil
            localSetup = nil; localReport = nil; resetAISession(); localMovedFrom = nil
            enterConnect(thisMac: true)
        case .managedCloud(let phase):
            managedCloudState = phase
        case .herdrTest(let outcome, let bots):
            showsResumeHint = false
            if case .connected(let server, _, let offer) = outcome {
                let rootChanged = aiSessionWorkspaceRoot != nil && offer.workspaceRoot != nil
                    && aiSessionWorkspaceRoot != offer.workspaceRoot
                if server != aiSessionServer || rootChanged { resetAISession() }
                aiSessionServer = server
                if let root = offer.workspaceRoot { aiSessionWorkspaceRoot = root }
            }
            herdrOutcome = outcome; herdrTested = herdr; herdrBots = bots
            if case .nothingHere = outcome {} else { localSetup = nil }
            guard let offer = herdrOffer, !offer.programs.isEmpty || step == .herdr || step == .ais else {
                // A saved server that cannot be used shows its own Connect screen, with the reason.
                if step != .welcome { history = history.first == .welcome ? [.welcome] : place == .local ? [] : [.herdr]; step = .herdr }
                return
            }
            let previousMain = mainBot
            mainBot.begin(offer: offer, bots: bots)
            if explicitlySelectedMainProgram {
                mainBot.template = previousMain.template
                if offer.program(previousMain.template) == nil { mainBot.model = previousMain.model }
            }
            moreBots = []; mainProjects = []
        case .advance:
            if step == .herdr, herdrReady { go(.ais) }
            else if step == .ais, aisReady {
                chooseReadyMainProgram()
                go(.mainBot)
            }
            else if step == .mainBot, mainBotReady, !moreChoices.isEmpty { moreBots.formIntersection(moreChoices.map(\.template)); go(.moreBots) }
            else if step == .mainBot, mainBotReady, offersProjects { go(.projects) }
            else if step == .moreBots, offersProjects { go(.projects) }
        case .back:
            guard canGoBack, let previous = history.popLast() else { return }
            let left = step
            step = previous
            // Leaving Connect undoes its Test, and from a server it leads back to This Mac.
            if left == .herdr || previous == .welcome {
                showsResumeHint = false; managedCloudSelected = false; managedCloudState = nil; herdrOutcome = nil; herdrTested = nil
                localSetup = nil; localReport = nil; localMovedFrom = nil; resetAISession()
                if previous == .herdr { place = .local; herdr = HerdrServerDraft(kind: .local) }
            }
        case .localSetup(let phase): localSetup = phase
        case .localReport(var report):
            if report?.port == localReport?.port {
                if report?.did == nil { report?.did = localReport?.did }
                if report?.firstTime == nil { report?.firstTime = localReport?.firstTime }
            }
            localReport = report
        case .aiRows(let rows):
            aiOfferNeedsRefresh = false
            if let codex = rows?.first(where: \.isCodex) {
                codexPreparation.record(needed: codex.preparationNeeded, steps: codex.preparation)
            }
            aiRows = rows?.map { applyingCodexPreparation(to: $0) }
            if !explicitlySelectedMainProgram,
               aiRows?.contains(where: { $0.template == mainBot.template && $0.needsPreparationRetry }) == true {
                mainBot.template = ""
                mainBot.model = HerdrModelChoice.recommended
            }
            if step == .mainBot {
                if aisReady { chooseReadyMainProgram() } else { step = .ais }
            }
        case .aiOfferRefreshFailed:
            aiOfferNeedsRefresh = true
            aiRows = aiRows?.map { row in
                guard row.state == .working else { return row }
                var pending = row
                pending.state = .failed("Check again to verify the result on the server.")
                return pending
            }
        case .aiRow(let row):
            if let index = aiRows?.firstIndex(where: { $0.id == row.id }) {
                if row.isCodex { codexPreparation.record(needed: row.preparationNeeded, steps: row.preparation) }
                let refreshed = applyingCodexPreparation(to: row)
                aiRows?[index] = refreshed
            }
        }
    }

    private mutating func chooseReadyMainProgram() {
        guard !explicitlySelectedMainProgram else { return }
        let current = usableAIs.first { $0.template == mainBot.template }
        if let first = usableAIs.first, current == nil || (first.state == .signedIn && current?.state != .signedIn),
           let template = first.template {
            mainBot.template = template
            mainBot.model = HerdrModelChoice.recommended
        }
    }

    private func applyingCodexPreparation(to row: HerdrAIRow) -> HerdrAIRow {
        guard row.isCodex else { return row }
        var refreshed = row
        refreshed.preparationNeeded = codexPreparation.needed
        refreshed.preparation = codexPreparation.steps
        if refreshed.needsPreparationRetry && !refreshed.canAdd && !refreshed.preparationUnverified {
            refreshed.needsWorkspaceUpdate = true
        }
        return refreshed
    }

    private mutating func resetAISession() {
        aiSessionServer = nil
        aiSessionWorkspaceRoot = nil
        aiRows = nil
        aiOfferNeedsRefresh = false
        codexPreparation = HerdrCodexPreparation()
        explicitlySelectedMainProgram = false
    }

    /// This Mac is where the window opens; a server is behind it. An install with a server comes from `welcome`.
    private mutating func enterConnect(thisMac: Bool) {
        if step == .welcome { go(.herdr); return }
        if history.first != .welcome { history = thisMac ? [] : [.herdr] }
        step = .herdr
    }

    private mutating func go(_ next: Step) { history.append(step); step = next }
}
