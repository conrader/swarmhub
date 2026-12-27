import AppKit
import SwiftUI

/// Offers to move the app to Applications when it runs from a disk image or the Downloads folder, where it cannot
/// reliably update itself. Nothing in Applications is replaced without a yes, a copy that is open there is never
/// touched, and an older one goes to the Trash.
enum MoveToApplications {
    enum Place: Equatable { case diskImage, downloads, translocated }

    /// Where `app` runs from, when that is a place to move out of; nil anywhere else (also a writable external disk).
    static func place(of app: URL, downloads: URL?, volumeIsReadOnly: Bool) -> Place? {
        let path = app.standardizedFileURL.path
        // macOS runs a freshly downloaded app from a read-only copy at such a path.
        if path.contains("/AppTranslocation/") { return .translocated }
        if path.hasPrefix("/Volumes/"), volumeIsReadOnly { return .diskImage }
        if let downloads, path.hasPrefix(downloads.standardizedFileURL.path + "/") { return .downloads }
        return nil
    }

    static func currentPlace(_ running: Bundle = .main) -> Place? {
        guard running.bundleIdentifier == SingleInstallation.bundleID, running.bundleURL.pathExtension == "app",
              !SingleInstallation.isInstalled(running.bundleURL) else { return nil }
        let readOnly = (try? running.bundleURL.resourceValues(forKeys: [.volumeIsReadOnlyKey]))?.volumeIsReadOnly ?? false
        return place(of: running.bundleURL, downloads: FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first, volumeIsReadOnly: readOnly)
    }

    /// What is at the place in Applications already.
    struct Installed: Equatable, Sendable {
        /// It is this app, not a link or another app of the same name.
        var isOurs: Bool
        var info: AppBuildInfo
        var isIntact: Bool
        var isRunning = false
    }

    enum Problem: Error, Equatable { case otherApp, installedIsOpen, notCopied }
    enum Plan: Equatable {
        case copy, openInstalled, replace(version: String), refuse(Problem)
    }

    static func plan(running: AppBuildInfo, installed: Installed?) -> Plan {
        guard let installed else { return .copy }
        guard installed.isOurs else { return .refuse(.otherApp) }
        if installed.isIntact, !SingleInstallation.isNewer(running, than: installed.info) { return .openInstalled }
        return installed.isRunning ? .refuse(.installedIsOpen) : .replace(version: installed.info.version)
    }

    static func installed(at url: URL) -> Installed? {
        guard let kind = try? FileManager.default.attributesOfItem(atPath: url.path)[.type] as? FileAttributeType else { return nil }
        guard kind == .typeDirectory, let bundle = Bundle(url: url), bundle.bundleIdentifier == SingleInstallation.bundleID else {
            return Installed(isOurs: false, info: AppBuildInfo(version: ""), isIntact: false)
        }
        return Installed(isOurs: true, info: .current(bundle: bundle), isIntact: SingleInstallation.verifiesSignature(url))
    }

    /// Copies `source` beside `target`, checks the copy, and only then puts it in place. Without `replacing`, anything
    /// at `target` is left alone. `setAside` takes an old copy away and says where it went; it comes back when the last
    /// step fails.
    static func install(_ source: URL, at target: URL, replacing: Bool, verify: (URL) -> Bool = SingleInstallation.verifiesSignature,
                        setAside: (URL) throws -> URL? = MoveToApplications.trash) throws {
        let files = FileManager.default
        let draft = target.deletingLastPathComponent().appending(path: ".SwarmHub-\(UUID().uuidString).app", directoryHint: .isDirectory)
        defer { try? files.removeItem(at: draft) }
        do { try files.copyItem(at: source, to: draft) } catch { throw Problem.notCopied }
        guard verify(draft) else { throw Problem.notCopied }
        clearQuarantine(draft)
        var old: URL?
        if files.fileExists(atPath: target.path) {
            guard replacing else { throw Problem.otherApp }
            do { old = try setAside(target) } catch { throw Problem.notCopied }
        }
        do { try files.moveItem(at: draft, to: target) } catch {
            if let old { try? files.moveItem(at: old, to: target) }
            throw Problem.notCopied
        }
    }

    static func trash(_ url: URL) throws -> URL? {
        var gone: NSURL?
        try FileManager.default.trashItem(at: url, resultingItemURL: &gone)
        return gone as URL?
    }

    /// The person opened this app already and its signature was just checked. Without this macOS would go on running
    /// the copy from a read-only place, as it does until an app is moved in Finder.
    private static func clearQuarantine(_ app: URL) {
        let inside = FileManager.default.enumerator(at: app, includingPropertiesForKeys: nil)?.compactMap { $0 as? URL } ?? []
        for url in [app] + inside { removexattr(url.path, "com.apple.quarantine", XATTR_NOFOLLOW) }
    }

    /// Opens `app` once this process has ended, so two copies never use the same store. Gives up when the app stays open.
    static func openAfterQuit(_ app: URL) throws {
        let helper = Process()
        helper.executableURL = URL(fileURLWithPath: "/bin/sh")
        helper.arguments = ["-c", """
            n=0
            while /bin/kill -0 "$1" 2>/dev/null; do
                n=$((n + 1)); [ "$n" -gt 150 ] && exit 0
                /bin/sleep 0.2
            done
            exec /usr/bin/open "$2"
            """, "sh", String(ProcessInfo.processInfo.processIdentifier), app.path]
        try helper.run()
    }

    static func line(for problem: Problem) -> String {
        switch problem {
        case .otherApp: L10n.tr("Another app named %@ is already in Applications. Rename or remove it, then try again.", AppConstants.name)
        case .installedIsOpen: L10n.tr("Quit the %@ that is open from Applications, then try again.", AppConstants.name)
        case .notCopied: L10n.tr("Drag %@ to the Applications folder in Finder, then open it there.", AppConstants.name)
        }
    }
}

@MainActor final class MoveToApplicationsModel: ObservableObject {
    static let shared = MoveToApplicationsModel(available: !DockIconCoordinator.isAutomatedRun() && MoveToApplications.currentPlace() != nil)
    static let declinedKey = "moveToApplications.declined"

    /// The menu item is there for as long as the app runs from such a place; the banner only until "Not Now".
    let available: Bool
    @Published private(set) var declined: Bool
    @Published private(set) var moving = false
    /// The app is quitting to open again from Applications: a setup window that closes with it was not dismissed.
    private(set) var isLeaving = false
    private let defaults: UserDefaults

    init(available: Bool, defaults: UserDefaults = .standard) {
        self.available = available
        self.defaults = defaults
        declined = available && defaults.bool(forKey: Self.declinedKey)
    }

    var showsBanner: Bool { available && !declined }

    func decline() {
        declined = true
        defaults.set(true, forKey: Self.declinedKey)
    }

    func move() {
        guard available, !moving else { return }
        moving = true
        Task {
            defer { moving = false }
            let source = Bundle.main.bundleURL, target = SingleInstallation.installedURL
            var installed = await Task.detached { MoveToApplications.installed(at: target) }.value
            installed?.isRunning = NSRunningApplication.runningApplications(withBundleIdentifier: SingleInstallation.bundleID)
                .contains { $0.bundleURL.map(SingleInstallation.isInstalled) == true }
            do {
                let replacing: Bool
                switch MoveToApplications.plan(running: .current(), installed: installed) {
                case .openInstalled: try leave(for: target); return
                case .refuse(let problem): throw problem
                case .copy: replacing = false
                case .replace(let version):
                    guard confirmReplacing(version) else { return }
                    replacing = true
                }
                try await Task.detached { try MoveToApplications.install(source, at: target, replacing: replacing) }.value
                try leave(for: target)
            } catch {
                let alert = NSAlert()
                alert.messageText = L10n.tr("%@ couldn’t be moved", AppConstants.name)
                alert.informativeText = MoveToApplications.line(for: error as? MoveToApplications.Problem ?? .notCopied)
                alert.runModal()
            }
        }
    }

    private func confirmReplacing(_ version: String) -> Bool {
        let alert = NSAlert()
        alert.messageText = L10n.tr("Replace %@ %@ in Applications?", AppConstants.name, version)
        alert.informativeText = L10n.tr("This copy is newer. The old one goes to the Trash.")
        alert.addButton(withTitle: L10n.tr("Replace"))
        alert.addButton(withTitle: SetupCopy.cancel)
        return alert.runModal() == .alertFirstButtonReturn
    }

    private func leave(for app: URL) throws {
        try MoveToApplications.openAfterQuit(app)
        isLeaving = true
        NSApp.terminate(nil)
    }
}

/// One quiet line with the move and a "Not Now" that is remembered.
struct MoveToApplicationsBanner: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var model = MoveToApplicationsModel.shared

    var body: some View {
        if model.showsBanner {
            VStack(alignment: .leading, spacing: 8) {
                SetupInlineBanner(symbol: "arrow.down.app.fill",
                                  text: L10n.tr("Move %@ to your Applications folder?", AppConstants.name) + " "
                                    + L10n.tr("It’s running from a temporary place. In Applications it stays put and can update itself."))
                HStack(spacing: 10) {
                    Button(L10n.tr("Move to Applications")) { if !store.localServiceSetupInProgress { model.move() } }
                        .disabled(model.moving)
                    Button(L10n.tr("Not Now")) { model.decline() }
                    if model.moving { ProgressView().controlSize(.small) }
                }.buttonStyle(.appleSecondary).controlSize(.small)
            }
        }
    }
}
