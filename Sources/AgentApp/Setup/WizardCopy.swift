import Foundation

/// Every visible string of the setup wizard's own steps: where bots run, the result of Connect, the main bot and
/// the optional bots. The fields of the Connect step keep their words in `SetupCopy` (they are shared with Settings).
/// The wizard says "bot" (a "helper" is something a bot starts), "AI" for the agent program a bot runs on and "access
/// key" for the server's secret. It names no AI and no model itself: those names come from the server.
enum WizardCopy {
    static let checkingRemote = "Checking the SSH account and installed workspace…"
    static let checkingRemoteRelease = "Checking the signed workspace release…"
    static let verifyingRemoteDownload = "Verifying the downloaded workspace…"
    static let sendingRemote = "Sending the verified workspace over SSH…"
    static let updatingRemote = "Updating the workspace on the server to the latest release…"
    static let startingRemote = "Starting the workspace on the server…"
    static let checkingRemoteAIs = "Checking which AIs the server can run…"

    static func remoteDownload(_ transfer: WorkspaceRelease.DownloadProgress) -> String {
        let percent = Int(100 * Double(transfer.received) / Double(max(transfer.total, 1)))
        let attempt = transfer.attempt > 1 ? " (attempt " + String(transfer.attempt) + ")" : ""
        return "Downloading the workspace" + attempt + "… " + String(percent) + "%"
    }

    /// Whether a server's setup can still be stopped at this status: until the program is sent, nothing on it changed.
    static func remoteCanStop(at status: String?) -> Bool {
        guard let status else { return false }
        return ![sendingRemote, updatingRemote, startingRemote, checkingRemoteAIs].contains(status)
    }

    static let setUpServer = "Set up on server"
    static func serverSetupTitle(_ host: String) -> String { "Set up SwarmHub on " + host }
    static func settingUpServer(_ host: String) -> String { "Setting up on " + host + "…" }
    static func serverSetupDetail(port: Int) -> String { "Install and start the workspace for this SSH account on port " + String(port) + "." }

    /// The two steps everyone goes through.
    // phase 2: remove (one server: the wizard no longer offers another host).
    static let addHost = "Add a host"
    static var steps: [String] { [SetupCopy.test, L10n.tr("Your AI")] }
    static var mainStep: String { L10n.tr("Your bot") }
    /// The optional step after the bots, on a server that can add project servers.
    static var projectsStep: String { L10n.tr("Projects") }
    /// `name`: the step's own name where it is not one of them (the projects, which come last wherever they are offered).
    static func stepLabel(_ index: Int, of count: Int = steps.count, name: String? = nil) -> String { stepOf(index, count) + ": " + (name ?? steps[min(max(index, 0), steps.count - 1)]) }
    static func stepOf(_ index: Int, _ count: Int = steps.count) -> String { L10n.tr("Step %@ of %@", String(index + 1), String(count)) }
    /// The header of the window: the step's name, and under it which of the two it is.
    static func frameTitle(_ flow: SetupFlow) -> String {
        switch flow.step {
        case .welcome: L10n.tr("Your server")
        case .herdr: flow.managedCloudSelected ? ManagedHosting.cloudTitle : flow.herdr.kind == .local ? localHeader : sshHeader
        case .ais: L10n.tr("Your AI")
        case .mainBot: mainStep
        case .moreBots: moreTitle
        case .projects: projectsTitle
        case .browser: browserTitle
        }
    }
    static func frameStep(_ flow: SetupFlow) -> String {
        SetupFlow.Step.coreSteps.contains(flow.step) || flow.step == .welcome ? stepOf(flow.stepIndex) : optionalBadge
    }
    static func progress(_ flow: SetupFlow) -> String {
        switch flow.step {
        case .mainBot: mainStep
        case .moreBots: optionalBadge + " · " + moreTitle
        case .projects: optionalBadge + " · " + projectsTitle
        case .browser: optionalBadge + " · " + L10n.tr("Browser")
        default: stepLabel(flow.stepIndex)
        }
    }

    static var next: String { L10n.tr("Continue") }
    static var skipForNow: String { L10n.tr("Skip for now") }
    static var optionalBadge: String { L10n.tr("Optional") }
    static var trySamplesInstead: String { L10n.tr("Look around with sample bots first") }
    static var allowHelpers: String { L10n.tr("Give this bot instructions for starting helpers") }
    static var allowHelpersDetail: String { L10n.tr("Lets this bot start helper sessions for longer or parallel tasks.") }

    static var useServer: String { L10n.tr("Use a server instead") }

    // 1 Where bots run. The places keep the titles Settings uses for them (`SetupCopy.herdrLocalTitle` and the rest).
    static var welcomeTitle: String { L10n.tr("Welcome to %@", AppConstants.name) }
    static var welcomeIntro: String { L10n.tr("Your bots answer in chats and work on tasks for you. You need an account with one AI service.") }
    static var welcomeSavedTitle: String { L10n.tr("Set up a bot") }
    static var welcomeSavedIntro: String { L10n.tr("Choose your server to check its AIs and set up or switch your main bot.") }
    static var privacy: String { L10n.tr("Even on this Mac, your AI provider may receive messages and files you share. Its usage limits and charges may apply.") }
    static var resumeTitle: String { L10n.tr("Resume setup") }
    static var resume: String { L10n.tr("Choose Connect to go on with the setup. Only your choice of computer was remembered.") }
    static var whereTitle: String { L10n.tr("Where should your bots run?") }
    static var sshDetail: String { L10n.tr("Connect to a server you already run over SSH or Tailscale.") }
    static var addressDetail: String { L10n.tr("For a server whose port you already forwarded to this Mac.") }
    /// The fold on the first step that holds the way few people need.
    static var otherWays: String { L10n.tr("Advanced") }

    // 2 Connect
    static var localHeader: String { SetupCopy.herdrLocalTitle }
    static var localSetupHeader: String { L10n.tr("Set up this Mac") }
    static var sshHeader: String { L10n.tr("Your server") }
    static var addressHeader: String { L10n.tr("Your server") }
    static var localIntro: String { L10n.tr("%@ checks whether this Mac is ready for your bots.", AppConstants.name) }
    static var localSetupIntro: String { L10n.tr("%@ installs a background service, Herdr Core to keep your bots running, and a folder for their work. You can remove the service later in Settings.", AppConstants.name) }
    static var sshIntro: String { L10n.tr("Enter the address you use to sign in over SSH, such as user@my-server. %@ asks before it installs anything there.", AppConstants.name) }
    static var addressIntro: String { L10n.tr("Give its address and access key.") }
    static var details: String { L10n.tr("Connection details") }
    static func connected(_ name: String) -> String { L10n.tr("%@ is ready", name) }
    static var notConnected: String { L10n.tr("Not connected yet") }
    static var notReady: String { L10n.tr("Connected, but not ready yet") }
    static let copy = "Copy"
    static let copied = "Copied"
    static func canRun(_ names: String, count: Int) -> String { L10n.tr("Your bots can run on %@.", names) }
    static var connectDetailsHint: String { L10n.tr("Need a custom port, SSH key, or access key? Open Connection details below.") }
    static var localDownloadRecovery: String { L10n.tr("Check your internet connection, then try again.") }
    /// Connected to a server that has no AI for bots yet: the next step gets one.
    static var noAIsYet: String { L10n.tr("Next, add an AI for your bots.") }
    static func nothingHere(port: Int) -> String { L10n.tr("This Mac is not set up to run bots yet") }
    static var nothingElse: String { L10n.tr("Or go back and choose a server that is already set up.") }

    // 2 Connect, on a Mac where nothing runs yet: the app sets it up after one clear yes.
    static var serviceItem: String { L10n.tr("The %@ service", AppConstants.name) }
    static var serviceDetail: String { L10n.tr("Runs your bots, also while the app is closed. Starts when you log in. In your home folder, in .local/bin.") }
    static let coreItem = "Herdr Core"
    static var coreDetail: String { L10n.tr("Keeps each bot’s AI program running. Downloaded from Herdr (herdr.dev) and checked before it is installed.") }
    static var coreThere: String { L10n.tr("Already on this Mac.") }
    static var folderItem: String { L10n.tr("A folder for your bots’ work") }
    static var folderDetail: String { L10n.tr("swarmhub-agents, in your home folder.") }
    static var partsTitle: String { L10n.tr("What will be installed on this Mac") }
    static var removeLater: String { L10n.tr("You can remove the service later in Settings.") }
    static var answersItem: String { L10n.tr("Answer my AI’s first questions for me") }
    static var macStopped: String { L10n.tr("The service is installed, but the part that runs your bots has stopped. Try again to start it.") }
    static var answersDetail: String {
        L10n.tr("Each AI asks once whether it may work in your bots’ folder and run the commands %@ gives it to show its steps and save its replies. %@ answers yes to these two for you. An AI also uses settings files it finds in a folder it trusts. Anything else it asks stays yours to answer.", AppConstants.name, AppConstants.name)
    }
    static var whatWasDone: String { L10n.tr("What was set up") }
    static var setUp: String { L10n.tr("Set Up This Mac") }
    static var settingUp: String { L10n.tr("Setting Up…") }
    static var fetching: String { "Downloading the \(AppConstants.name) service…" }
    static let fetchingDetail = "It is checked against the release’s signature before it is used."
    static let installing = "Installing the SwarmHub service…"
    static var installingDetail: String { L10n.tr("The service sets up its files and starts. This step can finish if you close the window.") }
    static var fetchingCore: String { L10n.tr("Downloading Herdr Core…") }
    static var setUpStopped: String { L10n.tr("Setup stopped") }
    static var setUpFailed: String { L10n.tr("This Mac could not be set up") }
    /// The usual port already answers for something else (a forward to a server): another one was taken, unasked.
    static func portMoved(from: Int, to: Int) -> String { "Port \(from) on this Mac is already in use, so \(AppConstants.name) uses port \(to) here." }
    /// A port another program holds: the fold with the port is where to change it.
    static func portBusy(_ port: Int) -> String { "Another program on this Mac already uses port \(port). Open Connection details below, choose another port (for example \(port + 1)), and try again." }

    // 3 Your AIs: each AI the server knows, installed and signed in from here.
    static var aiTitle: String { L10n.tr("Connect one AI") }
    static var aiIntro: String { L10n.tr("Your bots think with an AI service you have an account with. One is enough.") }
    static var aiOthers: String { L10n.tr("Use another AI") }
    static var aiNoAccount: String { L10n.tr("I don’t have an AI account") }
    static var aiNoAccountDetail: String { L10n.tr("Create one on the website of the company that makes the AI, then come back here. Some need a paid plan, which that company charges for. Until then you can look around with sample bots.") }
    static func quickStart(_ bot: String, ai: String) -> String { L10n.tr("Your first bot is called %@ and uses %@. You can change both later.", bot, ai) }
    static var startChatting: String { L10n.tr("Start Chatting") }
    static var customizeBot: String { L10n.tr("Customize Bot…") }
    static var aiChecking: String { L10n.tr("Checking your AIs…") }
    static var aiAgain: String { L10n.tr("Check Again") }
    static var aiInstall: String { L10n.tr("Install") }
    static var aiAdd: String { L10n.tr("Add") }
    static let aiRetryPreparation = "Retry preparation"
    static var aiSignIn: String { L10n.tr("Sign in") }
    static var aiUpdate: String { L10n.tr("Update") }
    static var aiUpdating: String { L10n.tr("Updating…") }
    static var aiCheckUpdates: String { L10n.tr("Check for Updates") }
    static func aiVersion(_ version: String) -> String { "v\(version)" }
    static func aiUpdateAvailable(from: String, to: String) -> String { "Update available: \(from) → \(to)" }
    static func aiUpdateAccessibility(_ name: String, to version: String) -> String { "Update \(name) to \(version)" }
    static func aiUpdated(_ name: String) -> String { "Updated \(name)." }
    static func aiDetected(_ name: String) -> String { "\(name) is signed in. Continue to choose your bot’s AI." }
    static var aiUnverified: String { L10n.tr("Sign-in couldn’t be verified. You can continue, but your first message may require sign-in.") }
    static var aiRefreshFailed: String { L10n.tr("Couldn’t confirm the connection. Check again before continuing.") }
    static var aiStatusReady: String { L10n.tr("Ready") }
    static var aiNeedOne: String { L10n.tr("Sign in to one AI to continue.") }
    static let noAIsTitle = "This server lists no AIs"
    static let noAIsDetail = "Update the server in Settings → Software Update, then check again."
    /// What a row says while the server installs its AI: how much of the download is there, where the server can tell.
    static func aiInstallProgress(_ progress: HerdrClient.AIInstallProgress?) -> String {
        func megabytes(_ bytes: Int64) -> String { String((max(0, bytes) + 500_000) / 1_000_000) }
        switch progress?.stage {
        case "installing": return L10n.tr("Checking and installing…")
        case "downloading":
            let done = progress?.downloadedBytes ?? 0
            guard let total = progress?.totalBytes, total > 0 else { return L10n.tr("Downloading… %@ MB", megabytes(done)) }
            // Never 100% before the last byte is there.
            let percent = done >= total ? 100 : Int(Double(max(0, done)) / Double(total) * 100)
            return L10n.tr("Downloading %@ of %@ MB (%@)", megabytes(done), megabytes(total), "\(percent)%")
        default: return aiState(.working)
        }
    }
    /// What a row says about its AI.
    static func aiState(_ state: HerdrAIRow.State) -> String {
        switch state {
        case .checking: L10n.tr("Checking…")
        case .notInstalled(true, _): L10n.tr("Not installed")
        case .notInstalled(false, let how): how.isEmpty ? L10n.tr("Not installed") : L10n.tr("Not installed") + ". " + how
        case .notAdded: L10n.tr("Installed. Add it to use it with your bots.")
        case .signedOut(true): L10n.tr("Signed out")
        case .signedOut(false): "Signed out. Update the server to sign in from here."
        case .signedIn: L10n.tr("Signed in")
        case .unknown: "Sign-in not verified. This server cannot report sign-in."
        case .needsProvider: L10n.tr("No AI provider is connected in OpenCode. Connect one there, then check again.")
        case .working: L10n.tr("Working…")
        case .failed(let why): why
        }
    }

    // 4 The main bot
    static var mainTitle: String { L10n.tr("Your main bot") }
    static var mainIntro: String { L10n.tr("The bot you talk to first. It can set up other bots for you.") }
    static func reading(_ server: String) -> String { "Checking \(server)…" }
    static let mainChoice = "Main bot"
    static var mainNew: String { L10n.tr("A new bot") }
    static func mainExisting(_ name: String, isMain: Bool) -> String { isMain ? "\(name) (the main bot now)" : name }
    /// Under the name of the server's main bot, where the bots of a server are offered as tiles.
    static let mainNow = "The main bot now"
    /// Under the model a bot starts on unless another is chosen.
    static var defaultNote: String { L10n.tr("Default") }
    static var name: String { L10n.tr("Name") }
    static var instructions: String { L10n.tr("Instructions") }
    static var instructionsFold: String { L10n.tr("Instructions (optional)") }
    static var instructionsPrompt: String { L10n.tr("Optional: what it should know or do") }
    static var avatar: String { L10n.tr("Avatar") }
    static var avatarHelp: String { L10n.tr("Choose its avatar") }
    static var avatarHint: String { L10n.tr("Choose a shape and a color.") }
    static let program = "AI"
    static var model: String { L10n.tr("Model") }
    static func defaultModel(_ name: String) -> String { "\(name) (default)" }
    static func runsOn(_ server: String) -> String { L10n.tr("You can change all of this later.") }
    static func keeps(_ name: String, server: String, isMain: Bool) -> String {
        isMain ? "\(name) stays your main bot on \(server), just as it is."
            : "\(name) becomes your main bot on \(server). Nothing else about it changes."
    }
    static var nameMissing: String { L10n.tr("Give your main bot a name.") }
    static func nameTaken(_ name: String) -> String { "You already have a bot named \(name) here. Choose another name, or pick that bot above." }
    static let programMissing = "Choose an AI."
    /// Only a suggestion: the field is editable.
    static let suggestedName = "Jarvis"

    // 5 More bots
    static var moreTitle: String { L10n.tr("More bots") }
    static func moreIntro(server: String, main: String) -> String {
        "Optional. Add a bot for another AI now, or ask \(main) for more bots later."
    }
    static func moreDetail(_ program: String, model: String?) -> String {
        model.map { "Starts on \($0)." } ?? "Picks its own model."
    }
        static func create(_ name: String) -> String { L10n.tr("Create %@", name) }
    static var createMain: String { L10n.tr("Create main bot") }
    static func createBots(_ count: Int) -> String { "Create \(count) bots" }
    static func addBots(_ count: Int) -> String { count == 1 ? "Add 1 bot" : "Add \(count) bots" }
    static var finish: String { L10n.tr("Finish") }

    // 6 Projects on other servers (optional)
    static var projectsTitle: String { L10n.tr("Where are your projects?") }
    static func projectsIntro(server: String, main: String) -> String {
        "Optional. Choose the folders \(main) may use on \(server) or another server."
    }
    static var projectsSkip: String { L10n.tr("You can skip this and add projects later in Settings.") }
    static let projectsReading = "Checking for project servers…"
    static let projectsUnavailable = "Project servers cannot be added here yet"
    static let projectsFirst = "Name a first project"
    static func projectsFor(_ main: String) -> String { "Projects \(main) may use" }
    static func projectsMayUse(_ main: String, _ project: String) -> String { "\(main) may use \(project)" }
    static let projectsAnother = "Add another project…"

    // 7 A browser for the bots (optional, once they exist)
    static let browserTitle = BrowserBoxSwitch.setupTitle
    static func browserIntro(_ main: String) -> String {
        "Optional. \(main) is ready in the main window. With a browser of its own, it can open pages and do web work while you watch or take over."
    }
    static let browserLater = "Not now"
    static let browserLaterNote = "You can set it up later from a bot’s Desktop tab or in Settings → Servers."
    static var browserDone: String { L10n.tr("Done") }

    // After the wizard: under the composer of the chat it ends in.
    static func firstReply(_ name: String) -> String { L10n.tr("%@ starts with your first message, so the first reply takes a little longer.", name) }
    // Under the first answer: what the setup left for later.
    static var nextTitle: String { L10n.tr("What next?") }
    static var nextTools: String { L10n.tr("Connect your tools") }
    static var nextBot: String { L10n.tr("Add another bot") }
    static var nextLook: String { L10n.tr("Change name or avatar") }
    static var bringGrok: String { L10n.tr("Bring my Grok bot") }

    static func moreSummary(main: String, extraCount: Int) -> String {
        if extraCount == 0 { return "Ready to finish with \(main). Select any extra AI below if you want another bot now." }
        return extraCount == 1
            ? "Creating \(main) plus 1 extra bot."
            : "Creating \(main) plus \(extraCount) extra bots."
    }

    /// Static strings plus the functions with sample arguments; checked by the tests.
    static var all: [String] {
        steps + [stepLabel(0), next, skipForNow, optionalBadge, trySamplesInstead, allowHelpers, allowHelpersDetail,
                 welcomeTitle, welcomeIntro, welcomeSavedTitle, welcomeSavedIntro, whereTitle, useServer, sshDetail, addressDetail, otherWays,
                 localHeader, sshHeader, addressHeader, localIntro, localSetupIntro, sshIntro, addressIntro, details, connected("This Mac"), canRun("One", count: 1), canRun("One and Two", count: 2),
                 connectDetailsHint, localDownloadRecovery,
                 nothingHere(port: 8787), nothingElse, serviceItem, serviceDetail, coreItem, coreDetail, coreThere, folderItem, folderDetail, answersItem, answersDetail, whatWasDone, partsTitle, removeLater, macStopped, localSetupHeader,
                 setUp, settingUp, fetching, fetchingDetail, installing, installingDetail, fetchingCore, setUpStopped, setUpFailed, portBusy(8787), portMoved(from: 8787, to: 8788), aiTitle, aiIntro, aiOthers, aiNoAccount, aiNoAccountDetail, quickStart("Ada", ai: "One"), startChatting, customizeBot, mainStep, nextTitle, nextTools, nextBot, nextLook, bringGrok, aiChecking,
                 aiAgain, aiInstall, aiAdd, aiRetryPreparation, aiSignIn, aiUpdate, aiUpdating, aiCheckUpdates,
                 aiVersion("1.6.1"), aiUpdateAvailable(from: "1.5.25", to: "1.6.1"), aiUpdateAccessibility("One", to: "1.6.1"), aiUpdated("One"),
                 aiStatusReady, aiNeedOne, noAIsYet, noAIsTitle, noAIsDetail, aiState(.notInstalled(canInstall: false, how: "Install One.")),
                 aiState(.needsProvider), aiInstallProgress(.init(stage: "downloading", downloadedBytes: 1_000_000)),
                 aiInstallProgress(.init(stage: "downloading", downloadedBytes: 1_000_000, totalBytes: 2_000_000)), aiInstallProgress(.init(stage: "installing")),
                 aiState(.notAdded), aiState(.signedOut(canSignIn: false)), aiState(.signedIn), aiState(.unknown(canSignIn: false)), mainTitle, mainIntro, reading("This Mac"), mainChoice, mainNew, mainExisting("Ada", isMain: true),
                 mainExisting("Ada", isMain: false), name, instructions, instructionsFold, instructionsPrompt, avatar, avatarHelp, program, model, defaultModel("One"), runsOn("This Mac"),
                 keeps("Ada", server: "This Mac", isMain: true), keeps("Ada", server: "This Mac", isMain: false), nameMissing, nameTaken("Ada"), programMissing, suggestedName,
                 moreTitle, moreIntro(server: "This Mac", main: "Ada"), moreDetail("One", model: "First"), moreDetail("One", model: nil), moreSummary(main: "Ada", extraCount: 0), moreSummary(main: "Ada", extraCount: 2),
                 create("Ada"), createMain, createBots(2),
                 addBots(1), addBots(2), finish, firstReply("Ada"),
                 avatarHint, notConnected, notReady, copy, copied, mainNow, defaultNote,
                 projectsStep, stepLabel(4, of: 5, name: projectsStep), projectsTitle, projectsIntro(server: "This Mac", main: "Ada"), projectsSkip, projectsReading, projectsUnavailable,
                 browserTitle, browserIntro("Ada"), browserLater, browserLaterNote, browserDone,
                 projectsFirst, projectsFor("Ada"), projectsMayUse("Ada", "shop"), projectsAnother]
    }
}
