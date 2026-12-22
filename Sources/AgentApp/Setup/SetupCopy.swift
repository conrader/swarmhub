import Foundation

/// Every visible string of the setup window's Connect screen and of the server fields Settings shows too, in plain
/// words. The wizard's own words (its steps, results and the bots it creates) are in `WizardCopy`. Commands are
/// shown verbatim in monospace and are not copy.
enum SetupCopy {
    static var windowTitle: String { L10n.tr("Set up") }
    static var back: String { L10n.tr("Back") }
    static var cancel: String { L10n.tr("Cancel") }
    static var sampleLink: String { L10n.tr("Look around with sample bots") }
    static var test: String { L10n.tr("Connect") }
    static var testing: String { L10n.tr("Connecting…") }
    static var testAgain: String { L10n.tr("Try again") }
    static var failed: String { L10n.tr("The bot setup could not be saved. Any service or projects you installed are still in place. Try saving the bot again.") }
    static var thisMac: String { L10n.tr("this Mac") }

    // The ways to reach a server and the fields of its Connect screen.
    static var herdrLocalTitle: String { L10n.tr("This Mac") }
    static var herdrSSHTitle: String { L10n.tr("A server") }
    static var herdrAddressTitle: String { L10n.tr("A server by address") }
    static var herdrReadyMadeTitle: String { L10n.tr("Get a ready-made server from us") }
    static var herdrReadyMadeDetail: String { L10n.tr("We set it up and run it for you.") }
    static var herdrNameLabel: String { L10n.tr("Name") }
    static var herdrOptional: String { L10n.tr("Optional") }
    static var herdrPortLabel: String { L10n.tr("Port") }
    static var herdrServerLabel: String { L10n.tr("Server") }
    static var herdrServerPrompt: String { L10n.tr("my-server or user@my-server") }
    static var herdrKeyFileLabel: String { L10n.tr("SSH key file") }
    static var herdrKeyFilePrompt: String { L10n.tr("Optional, for example ~/.ssh/id_ed25519") }
    static var herdrChoose: String { L10n.tr("Choose…") }
    static var herdrAddressLabel: String { L10n.tr("Address") }
    static let herdrAddressPrompt = "http://127.0.0.1:8787"
    static var herdrAccessKeyLabel: String { L10n.tr("Access key") }
    static var herdrLocalKeyPrompt: String { L10n.tr("Read from this Mac") }
    static var herdrSSHKeyPrompt: String { L10n.tr("Read from the server") }
    static var herdrLocalCaption: String { L10n.tr("Leave the access key empty: %@ finds it on this Mac.", AppConstants.name) }
    static var herdrSSHKeyCaption: String { L10n.tr("Leave the access key empty: %@ finds it on the server.", AppConstants.name) }
    static var herdrAddressCaption: String {
        L10n.tr("The server only answers on its own computer, so forward its port to this Mac first (the same port number on both ends). Or go back and choose “A server”, and %@ does that for you.", AppConstants.name)
    }
    static func herdrNothingHere(port: Int) -> String { L10n.tr("This Mac is not set up to run bots yet (nothing answers on port %lld).", port) }
    static var herdrStartHelp: String { L10n.tr("Open the setup window (Settings → Set up…) and choose This Mac: %@ sets it up for you.", AppConstants.name) }

    // Settings → Servers, This Mac: taking the service away again.
    static var localServiceTitle: String { L10n.tr("The %@ service on this Mac", AppConstants.name) }
    static var localServiceDetail: String { L10n.tr("Runs your bots in the background and starts when you log in.") }
    static var localRemove: String { L10n.tr("Stop and Remove…") }
    static var localRemoveQuestion: String { L10n.tr("Stop the %@ service and remove it from this Mac?", AppConstants.name) }
    static var localRemoveDetail: String { L10n.tr("Your bots on this Mac stop answering until you set it up again, and their running AI programs are ended. What your AIs were told to trust for your bots is taken back. Your conversations, your bots’ files and Herdr Core stay.") }
    static var localRemoveConfirm: String { L10n.tr("Stop and Remove") }
    static var localRemoving: String { L10n.tr("Removing…") }
    static var localRemoved: String { L10n.tr("Removed from this Mac") }
    static func localKept(_ line: String) -> String { L10n.tr("Kept: %@", line) }

    /// Static strings only; the functions are checked with sample arguments by the tests.
    static var all: [String] { [windowTitle, back, cancel, sampleLink, test, testing, testAgain, failed, thisMac] + herdrScreen + ManagedHosting.all }
    static var herdrScreen: [String] {
        [herdrLocalTitle, herdrSSHTitle, herdrAddressTitle, herdrReadyMadeTitle, herdrReadyMadeDetail, herdrNameLabel, herdrOptional, herdrPortLabel, herdrServerLabel,
         herdrServerPrompt, herdrKeyFileLabel, herdrKeyFilePrompt, herdrChoose, herdrAddressLabel, herdrAddressPrompt,
         herdrAccessKeyLabel, herdrLocalKeyPrompt, herdrSSHKeyPrompt, herdrLocalCaption, herdrSSHKeyCaption, herdrAddressCaption,
         herdrNothingHere(port: 8787), herdrStartHelp, localServiceTitle, localServiceDetail, localRemove, localRemoveQuestion, localRemoveDetail, localRemoveConfirm,
         localRemoving, localRemoved, localKept("Herdr Core.")]
    }
}
