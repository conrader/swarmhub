import Foundation

/// P21 "Set up a new one" & Managed Cloud VPS onboarding contract.
/// Vendor-agnostic by design (no vendor name appears in the code). When `isAvailable` is false,
/// onboarding presents Managed Cloud clearly alongside This Mac with an instant fallback so new users
/// never hit a dead end. When a 1-click cloud provisioner is wired in behind `isAvailable = true`,
/// the wizard transitions directly from provisioning into the connected server's Your AIs → Main bot flow.
enum ManagedHosting {
    enum ProvisioningState: Equatable, Sendable {
        case comingSoon
        case readyToLaunch
        case provisioning(String)
        case failed(String)

        var isWorking: Bool {
            if case .provisioning = self { return true }
            return false
        }
    }

    struct ProvisionResult: Equatable, Sendable {
        let server: HerdrServer
        let key: String?
    }

    /// One constant; no vendor name appears in the code (a guard test keeps it that way).
    static let providerName = "Managed hosting"
    static let isAvailable = false

    static let cardTitle = "Set up a new one"
    static let cardDetail = "We run it for you."
    static let badge = "Coming soon"
    static let availableBadge = "1-click"
    static let title = "A ready-made server is coming soon."
    static let detail = "You will be able to get a ready-made server here without running anything yourself. It is not available yet; nothing is created, sent or charged."

    // Onboarding copy for the 1-click Managed Cloud workspace path (plain words, zero jargon).
    static let cloudTitle = "Managed cloud"
    static let cloudDetail = "Runs 24/7 on a private server we set up and manage for you — no server setup needed."
    static let cloudHeader = "Managed cloud"
    static let cloudIntro = "A private, always-on workspace managed for you with one click."
    static let cloudAlwaysOnTitle = "Always on, 24/7"
    static let cloudAlwaysOnDetail = "Your bots keep working even when your Mac is asleep or closed."
    static let cloudZeroSetupTitle = "One-click setup & updates"
    static let cloudZeroSetupDetail = "No SSH keys, ports, or manual server maintenance required."
    static let cloudSyncTitle = "Ready on Mac and iPhone"
    static let cloudSyncDetail = "Connect your iPhone right away with a single QR code."
    static let cloudLaunchButton = "Create Cloud Server"
    static let cloudLaunching = "Creating Cloud Server…"
    static let cloudRetryButton = "Try Again"
    static let cloudUseThisMacButton = "Start on This Mac Instead"
    static let cloudNotChargedNote = "Nothing is created, sent, or charged while Managed cloud is in preview."

    static var defaultProvisioningState: ProvisioningState {
        isAvailable ? .readyToLaunch : .comingSoon
    }

    static let all = [
        providerName, cardTitle, cardDetail, badge, availableBadge, title, detail,
        cloudTitle, cloudDetail, cloudHeader, cloudIntro,
        cloudAlwaysOnTitle, cloudAlwaysOnDetail, cloudZeroSetupTitle, cloudZeroSetupDetail,
        cloudSyncTitle, cloudSyncDetail, cloudLaunchButton, cloudLaunching,
        cloudRetryButton, cloudUseThisMacButton, cloudNotChargedNote
    ]
}
