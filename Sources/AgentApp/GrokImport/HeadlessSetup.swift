import AppKit
import SwiftUI

/// `AgentApp --render-setup <dir>`: renders the setup wizard's steps, the Settings pages, an agent's settings, the
/// chat the wizard ends in, and the empty state to PNG (`HeadlessHerdrShots`). Everything comes from a synthetic
/// in-memory store, key store and settings suite, and Test results are built in memory: no network, no Keychain,
/// nothing of the real app is read or written. Refuses a directory inside the repository, like `--render-snapshot`.
@MainActor enum HeadlessSetup {
    static let size: NSSize = SetupView.size
    static let settingsSize = NSSize(width: 760, height: 560)
    /// `--light` renders every shot in the light appearance; dark is the app's default.
    static var scheme = ColorScheme.dark
    /// `--language <code>` renders in that language. `--only <prefix>`: nil renders everything.
    static var only: String?

    static func run(arguments: [String]) -> Int32 {
        guard let flag = arguments.firstIndex(of: "--render-setup"), arguments.indices.contains(flag + 1) else {
            print("Usage: AgentApp --render-setup <dir>"); return 64
        }
        let directory = URL(fileURLWithPath: (arguments[flag + 1] as NSString).expandingTildeInPath, isDirectory: true)
        scheme = arguments.contains("--light") ? .light : .dark
        L10n.renderLocale = arguments.firstIndex(of: "--language").flatMap { arguments.indices.contains($0 + 1) ? arguments[$0 + 1] : nil }
        only = arguments.firstIndex(of: "--only").flatMap { arguments.indices.contains($0 + 1) ? arguments[$0 + 1] : nil }
        return HeadlessRunLoop.wait { await render(to: directory, output: { print($0); fflush(stdout) }) }
    }

    static func render(to directory: URL, output: (String) -> Void) async -> Int32 {
        if let repo = HeadlessSnapshot.enclosingRepository(of: directory) { output("Refused: \(directory.path) is inside the repository \(repo.path)."); return 2 }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        } catch { output("Cannot create \(directory.path): \(error.localizedDescription)"); return 1 }
        let updater = AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"])
        var failures = 0
        func write(_ name: String, _ data: Data?) {
            let file = directory.appending(path: "\(name).png")
            if let data, (try? data.write(to: file)) != nil { output("\(file.path) \(data.count) bytes") } else { failures += 1; output("Failed: \(name)") }
        }
        // `--only <prefix>` renders the shots whose name starts with it (a quick look at one screen).
        let only = Self.only
        func wanted(_ name: String, _ data: Data?) { if only.map(name.hasPrefix) ?? true { write(name, data) } }
        if only.map({ $0.hasPrefix("herdr") }) ?? true {
            await HeadlessHerdrShots.render(write: wanted) { view, shotStore, size in await png(view, store: shotStore, updater: updater, size: size) }
        }
        if only.map({ $0.hasPrefix("onboarding") }) ?? true {
            await HeadlessOnboardingShots.render(write: wanted) { view, shotStore, size in await png(view, store: shotStore, updater: updater, size: size) }
        }
        if only.map({ $0.hasPrefix("polish") }) ?? true {
            await HeadlessPolishShots.render(write: wanted) { view, shotStore, size in await png(view, store: shotStore, updater: updater, size: size) }
        }
        if only.map({ $0.hasPrefix("readme") }) ?? true {
            await HeadlessPolishShots.renderReadme(write: wanted) { view, shotStore, size in await png(view, store: shotStore, updater: updater, size: size) }
        }
        if only != nil { output("Rendered setup to \(directory.path); \(failures) failed"); return failures == 0 ? 0 : 1 }
        let empty = SetupPreview.makeStore(); empty.isSetupPreview = false
        write("empty-state", await png(SetupEmptyState().frame(width: settingsSize.width, height: settingsSize.height).background(AppColor.chat), store: empty, updater: updater, size: settingsSize))
        output("Rendered setup to \(directory.path); \(failures) failed")
        return failures == 0 ? 0 : 1
    }

    static func png<V: View>(_ view: V, store: AppStore, updater: AppUpdater, size: NSSize, scheme: ColorScheme? = nil) async -> Data? {
        // The accent every window of the app carries (`AgentAppMain`), so a shot shows the app's own colour.
        let accent = AppTheme.accentColor(for: store.defaults.string(forKey: "accent") ?? AppTheme.defaultAccent)
        return await SnapshotRenderer.png(view.tint(accent).environmentObject(store).environmentObject(updater).defaultAppStorage(store.defaults), size: size, scheme: scheme ?? Self.scheme)
    }
}
