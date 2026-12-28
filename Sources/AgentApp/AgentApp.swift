import AppKit
import Darwin
import SwiftUI

@main struct AgentAppMain: App {
    @StateObject private var store: AppStore
    @StateObject private var updater: AppUpdater
    @NSApplicationDelegateAdaptor(AppIconAppearance.self) private var iconAppearance
    @AppStorage("appearance") private var appearance = AppTheme.defaultPreference
    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    private let snapshotAppearance: String?
    private let enableMenuBarExtra: Bool
    init() {
        if let code = HeadlessCommands.runIfRequested() { exit(code) }
        let launchCheck = CommandLine.arguments.contains(SingleInstallation.launchCheckFlag)
        #if !DEBUG
        if !UpdateConfiguration.isAutomated(environment: ProcessInfo.processInfo.environment, arguments: CommandLine.arguments),
           SingleInstallation.redirectOlderCopy() { exit(0) }
        #endif
        if launchCheck {
            AppIconAppearance.applyAtLaunch()
            let preview = SetupPreview.makeStore()
            _store = StateObject(wrappedValue: preview)
            _updater = StateObject(wrappedValue: AppUpdater())
            snapshotAppearance = nil
            enableMenuBarExtra = false
            // The event loop must start. A desktop session is optional for the installer verification.
            DispatchQueue.main.async { exit(EXIT_SUCCESS) }
            return
        }
        AppIconAppearance.applyAtLaunch()
        snapshotAppearance = ProcessInfo.processInfo.environment["AGENTAPP_APPEARANCE"]
        // The test build runs beside the installed app: sample chats only, no menu bar item, no updates, no statistics, no log.
        let isPreviewBuild = PreviewTeam.isPreviewBuild
        enableMenuBarExtra = !DockIconCoordinator.isAutomatedRun() && !isPreviewBuild
        let appStore: AppStore
        if CommandLine.arguments.contains("--agent-qa-window") {
            do { appStore = try AgentQA.windowStore() }
            catch {
                FileHandle.standardError.write(Data("Could not open sample workspace: \(error.localizedDescription)\n".utf8))
                exit(EXIT_FAILURE)
            }
        } else {
            appStore = isPreviewBuild ? PreviewTeam.makeStore() : SetupPreview.isRequested() ? SetupPreview.makeStore()
                : AppStore(demoMode: ProcessInfo.processInfo.environment["AGENTAPP_SNAPSHOT"] != nil)
        }
        SidebarWidth.migrate(in: appStore.defaults)
        _store = StateObject(wrappedValue: appStore)
        if let path = UISmoke.reportPath() { UISmoke.start(store: appStore, path: path) }
        PerformanceMetrics.reportReady()
        if ProcessInfo.processInfo.environment["AGENTAPP_BENCHMARK"] == "1" { exit(0) }
        if let path = ProcessInfo.processInfo.environment["AGENTAPP_SNAPSHOT"] { SnapshotRenderer.capture(store: appStore, to: path); exit(0) }
        _updater = StateObject(wrappedValue: AppUpdater())
        if isPreviewBuild { return }
        if !TestRunGuard.isTestRun {
            UIClickDiagnostics.shared.attach(store: appStore)
            UIClickDiagnostics.shared.recordSessionStart()
            UIClickDiagnostics.shared.installClickAudit()
            UIInteractionLog.shared.start(store: appStore)
        }
        SoftwareUpdateModel.shared.startDailyChecks(store: appStore)
        AnonymousUsageStats.sendIfEnabled(store: appStore)
    }
    var body: some Scene {
        normalScenes
    }
    @SceneBuilder private var normalScenes: some Scene {
        WindowGroup(AppConstants.name, id: ContentView.windowID) {
            ContentView(workspaceColorScheme: AppTheme.colorScheme(for: snapshotAppearance ?? appearance)).openingExternalLinks()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .frame(minWidth: ChromeMetrics.minimumWidth, minHeight: 500)
        }
            .defaultSize(width: 1120, height: 760)
            .windowStyle(.hiddenTitleBar)
            .commands { AppCommands(store: store, updater: updater) }
        WindowGroup("Live terminals", for: TerminalBrowserRequest.self) { $request in
            if let request {
                WorkspaceTerminals(request: request).openingExternalLinks().environmentObject(store)
                    .defaultAppStorage(store.defaults)
                    .preferredColorScheme(AppTheme.colorScheme(for: snapshotAppearance ?? appearance))
            }
        }.defaultSize(width: 740, height: 480)
        WindowGroup("Browser Box", for: BrowserBoxWindowRequest.self) { $request in
            if let request {
                BrowserBoxWindow(request: request).openingExternalLinks().environmentObject(store)
                    .defaultAppStorage(store.defaults)
                    .preferredColorScheme(AppTheme.colorScheme(for: snapshotAppearance ?? appearance))
            }
        }.defaultSize(width: 1000, height: 720)
        Window("Keyboard Shortcuts", id: KeyboardShortcutsView.windowID) {
            KeyboardShortcutsView().openingExternalLinks()
                .preferredColorScheme(AppTheme.colorScheme(for: appearance))
        }.windowResizability(.contentSize)
        Window(SetupCopy.windowTitle, id: SetupView.windowID) {
            SetupView().openingExternalLinks()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
                .preferredColorScheme(AppTheme.colorScheme(for: appearance))
                .tint(AppTheme.accentColor(for: accent))
        }.defaultSize(width: SetupView.size.width, height: SetupView.size.height)
            .windowResizability(.contentMinSize)
        Settings {
            SettingsView().openingExternalLinks()
                .environmentObject(store)
                .environmentObject(updater)
                .defaultAppStorage(store.defaults)
                .preferredColorScheme(AppTheme.colorScheme(for: appearance))
        }
            .defaultSize(SettingsWindowMetrics.standard)
            .windowStyle(.hiddenTitleBar)
            .windowResizability(.contentMinSize)
        MenuBarExtra(isInserted: .constant(enableMenuBarExtra)) {
            MenuBarMenuView()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
        } label: {
            MenuBarLabelView()
                .environmentObject(store)
        }
        .menuBarExtraStyle(.menu)
    }
}
