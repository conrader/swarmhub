import AppKit
import SwiftUI

/// Settings → Software Update: the one place that answers "is everything up to date?". It opens like
/// System Settings' own Software Update: the app's icon, one sentence and one button. Under it, this Mac's app with
/// its two switches, and every Herdr server as a card that says what runs there and what, if anything, is behind.
///
/// The app is updated by Sparkle (`AppUpdater`): Update All / Update Now installs directly without extra modal clicks
/// (and coordinates with workspace updates so the app relaunches only after the workspace finishes). The application
/// menu's Check for Updates… still opens Sparkle's interactive window with release notes. A server's workspace is
/// updated by the server itself (`SoftwareUpdateModel`); Herdr Core by Herdr's own command.
struct SoftwareUpdatePane: View {
    /// The app's own line, as plain values so a render needs no updater.
    struct AppLine: Equatable {
        var version: String
        var available: String? = nil
        var checking = false
        var installing: AppUpdater.InstallPhase = .idle
        var lastCheck: Date? = nil
        var problem: String? = nil
        var installProblem: String? = nil
        var queued = false
        /// Why this build cannot update itself (a development build); the switches are hidden with it.
        var unavailable: String? = nil
        var checksAutomatically = true, installsAutomatically = false, mayInstallAutomatically = true

        var isInstalling: Bool { installing != .idle }

        var state: SoftwareUpdateSummary.App {
            if isInstalling { return .updating }
            if checking { return .checking }
            if problem != nil { return .failed }
            if let available { return .available(available) }
            if installProblem != nil { return .failed }
            return unavailable == nil && lastCheck != nil ? .upToDate : .unknown
        }

        var sentence: String {
            if let unavailable { return unavailable }
            if let status = installing.statusSentence { return status }
            if queued { return "Update check queued. It will start when the updater is ready." }
            if checking { return "Checking…" }
            if let problem { return "Could not check: \(problem)" }
            if let installProblem {
                if let available { return "Version \(available) is available. Could not install update: \(installProblem)" }
                return "Could not install update: \(installProblem)"
            }
            if let available { return "Version \(available) is available. Installs automatically and relaunches \(AppConstants.name)." }
            guard let lastCheck else { return "Not checked yet." }
            return "Up to date. Last checked \(lastCheck.formatted(.relative(presentation: .named)))."
        }
    }

    @EnvironmentObject private var store: AppStore
    @EnvironmentObject private var updater: AppUpdater
    @ObservedObject private var live = SoftwareUpdateModel.shared
    @State private var release: UpdateStatus?
    private let info = AppBuildInfo.current()
    /// Renders: the servers' states and the app's line as given, and nothing is asked.
    var preset: SoftwareUpdateModel? = nil
    var presetApp: AppLine? = nil

    private var model: SoftwareUpdateModel { preset ?? live }
    private var app: AppLine {
        presetApp ?? AppLine(version: info.version + (info.build.map { " (\($0))" } ?? ""), available: updater.available, checking: updater.isChecking,
                             installing: updater.installPhase, lastCheck: updater.lastCheck, problem: updater.problem, installProblem: updater.installProblem,
                             queued: updater.manualCheckQueued, unavailable: updater.unavailableReason, checksAutomatically: updater.automaticallyChecksForUpdates,
                             installsAutomatically: updater.automaticallyDownloadsUpdates, mayInstallAutomatically: updater.automaticInstallPreferenceAvailable)
    }

    var body: some View {
        let servers = SoftwareUpdateModel.listed(store: store), app = app
        let summary = SoftwareUpdateSummary(app: app.state, servers: servers.map(model.state(for:)), isUpdatingAll: model.isUpdatingAll)
        VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
            VStack(spacing: 14) {
                HeroHeader(title: summary.headline, detail: Self.detail(summary, servers: servers.map(\.name))) { UpdateMark(summary: summary) }
                HStack(spacing: 10) {
                    if let action = summary.action { Button(action) { updateAll() }.buttonStyle(.appleProminent).controlSize(.large).keyboardShortcut(.defaultAction) }
                    Button("Check Now") { checkNow() }.buttonStyle(.appleSecondary).controlSize(.large).disabled(summary.isChecking || summary.isWorking || app.checking || app.isInstalling)
                }
            }.frame(maxWidth: .infinity)

            SettingsSectionCard(title: "This Mac") {
                VStack(alignment: .leading, spacing: 0) {
                    appRow(app, locked: summary.isWorking)
                    if app.unavailable == nil {
                        SettingsRowDivider()
                        SettingSwitch(
                            title: "Check for updates automatically",
                            detail: "Once a day, in the background. Nothing opens over your work: an update shows as a line in the sidebar and here.",
                            symbol: "clock.arrow.circlepath",
                            colour: AppColor.sky,
                            isOn: Binding(get: { app.checksAutomatically }, set: { updater.setAutomaticallyChecksForUpdates($0) })
                        )
                        SettingsRowDivider()
                        SettingSwitch(
                            title: "Install updates automatically",
                            detail: "A new version downloads in the background and installs when you quit \(AppConstants.name). Every update is checked against \(AppConstants.name)’s signing key before it is opened.",
                            symbol: "arrow.down.circle.fill",
                            colour: AppColor.sage,
                            isOn: Binding(get: { app.installsAutomatically }, set: { updater.setAutomaticallyDownloadsUpdates($0) })
                        )
                        .disabled(!app.mayInstallAutomatically)
                    }
                }
            }

            if !servers.isEmpty {
                VStack(alignment: .leading, spacing: 10) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(servers.count == 1 ? "Your server" : "Your servers")
                            .font(.subheadline.weight(.semibold))
                            .accessibilityAddTraits(.isHeader)
                        Text("A server runs the \(AppConstants.name) workspace beside Herdr Core. Updating the workspace restarts only the workspace: your agents keep running.")
                            .font(.callout)
                            .foregroundStyle(AppColor.secondaryText)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(.horizontal, 2)
                    ForEach(servers) { server in
                        ServerUpdateCard(server: server, state: model.state(for: server), stale: model.staleMachines[server.id] ?? [], canGoBack: model.canGoBack[server.id] ?? false,
                                         locked: summary.isWorking,
                                         update: { run { await $0.update(server, store: store) } }, check: { run { await $0.check(server, store: store) } },
                                         updateCore: { run { await $0.updateCore(server, store: store) } }, goBack: { run { await $0.goBack(server, store: store) } })
                    }
                }
            }
        }
        .task {
            guard preset == nil, presetApp == nil else { return }
            updater.checkQuietly()
            await live.refresh(store: store)
        }
    }

    /// One sentence under the headline: what is ready to install, or what was looked at. `servers`: their names, in
    /// the order of the summary's states.
    nonisolated static func detail(_ summary: SoftwareUpdateSummary, servers: [String]) -> String {
        if summary.isWorking {
            let serversWorking = summary.servers.contains { $0.isBusy && $0.phase != .checking }
            if serversWorking && summary.app == .updating {
                return "Updating the workspace and preparing \(AppConstants.name) to relaunch. Your agents keep running."
            }
            if serversWorking {
                return "The workspace restarts by itself. Your agents keep running."
            }
            if summary.app == .updating {
                return "\(AppConstants.name) will relaunch when the update is ready."
            }
            return "Finishing update check before installing…"
        }
        func list(_ names: [String]) -> String { names.count > 1 ? names.dropLast().joined(separator: ", ") + " and " + names[names.count - 1] : names.first ?? "" }
        if summary.updates > 0 {
            let ready = zip(servers, summary.servers).filter { $0.1.installable != nil }.map(\.0)
            let parts = [summary.appUpdate.map { "\(AppConstants.name) \($0)" }, ready.isEmpty ? nil : "the workspace on \(list(ready))"].compactMap { $0 }
            return list(parts).prefix(1).uppercased() + list(parts).dropFirst() + "."
        }
        return servers.isEmpty ? "\(AppConstants.name)." : "\(AppConstants.name) and the workspace on \(servers.count == 1 ? "your server" : "your \(servers.count) servers")."
    }


    private func appRow(_ app: AppLine, locked: Bool) -> some View {
        HStack(alignment: .center, spacing: 12) {
            AppIconMark(size: 40) { SymbolTile(symbol: "arrow.down.app.fill", colour: AppColor.sky, size: 36) }
            VStack(alignment: .leading, spacing: 3) {
                Text("\(AppConstants.name) \(app.version)").font(.headline)
                Text(app.sentence).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                if let release {
                    Text(release.message).font(.callout).foregroundStyle(AppColor.secondaryText)
                    if case .newer(let found) = release, let page = found.pageURL { Link(SimpleCopy.openRelease(found.name ?? found.tag), destination: page).font(.callout) }
                }
            }.frame(maxWidth: .infinity, alignment: .leading)
            if app.isInstalling || app.checking { ProgressView().controlSize(.small) }
            else if case .available = app.state { Button("Update") { installAppUpdate() }.buttonStyle(.appleProminent).disabled(locked) }
            else if app.state == .upToDate {
                FactChip(text: "Up to date", symbol: "checkmark.circle.fill", tone: .good)
                    .accessibilityLabel("Up to date")
            }
        }
    }

    private func run(_ work: @escaping @MainActor (SoftwareUpdateModel) async -> Void) {
        guard preset == nil else { return }
        let model = live
        Task { await work(model) }
    }

    private func checkNow() {
        guard preset == nil else { return }
        updater.checkQuietly()
        // A build that Sparkle cannot update (a development build) still says whether a newer release is out.
        if updater.unavailableReason != nil { Task { release = await ReleaseChecker.check(current: info.version) } }
        run { await $0.refresh(store: store) }
    }

    private func installAppUpdate() {
        guard preset == nil else { return }
        let updater = updater
        Task { _ = await updater.installUpdateNow() }
    }

    /// Coordinates workspace and client updates in a single click: awaits any in-flight checks, runs both concurrently
    /// when both are available, and relaunches the app automatically once the workspace finishes.
    private func updateAll() {
        guard preset == nil else { return }
        let model = live, updater = updater
        Task { await model.updateAll(store: store, updater: updater) }
    }
}

/// The app's icon with what the page says in one mark: a tick, an arrow, or a spinner.
private struct UpdateMark: View {
    let summary: SoftwareUpdateSummary
    var body: some View {
        AppIconMark(size: 76) { SymbolTile(symbol: "arrow.down.app.fill", colour: AppColor.sky, size: 66) }
            .overlay(alignment: .bottomTrailing) {
                Group {
                    if summary.isChecking || summary.isWorking { ProgressView().controlSize(.small).padding(5).background(.regularMaterial, in: Circle()) }
                    else if summary.updates > 0 { badge("arrow.down.circle.fill", AppColor.sky) }
                    else if summary.needsHand > 0 || summary.headline == "Could not check for updates" { badge("exclamationmark.circle.fill", AppColor.clay) }
                    else if summary.headline == "Everything is up to date" { badge("checkmark.circle.fill", AppColor.sage) }
                }.offset(x: 4, y: 4)
            }.accessibilityHidden(true)
    }
    private func badge(_ symbol: String, _ colour: Color) -> some View {
        Image(systemName: symbol).font(.system(size: 24)).symbolRenderingMode(.palette).foregroundStyle(.white, colour).background(Circle().fill(.white).padding(3))
    }
}

/// One server: what runs there, what is behind, and the one button that fixes it.
private struct ServerUpdateCard: View {
    let server: HerdrServer
    let state: HerdrServerUpdate
    /// Its project servers whose Herdr helper needs an update.
    let stale: [String]
    let canGoBack: Bool
    let locked: Bool
    let update: () -> Void, check: () -> Void, updateCore: () -> Void, goBack: () -> Void

    var body: some View {
        SettingsSectionCard {
            HStack(alignment: .top, spacing: 12) {
                SymbolTile(symbol: server.kind.mark.symbol, colour: server.kind.mark.colour, size: 36)
                VStack(alignment: .leading, spacing: 3) {
                    Text(server.name).font(.headline)
                    if let versions = Self.versions(state) { Text(versions).font(.callout).foregroundStyle(AppColor.secondaryText).textSelection(.enabled) }
                    if !state.line.isEmpty {
                        Text(state.line).font(.callout).foregroundStyle(warns ? AnyShapeStyle(.primary) : AnyShapeStyle(AppColor.secondaryText))
                            .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                    }
                    if let note = state.coreNote { Text(note).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true).textSelection(.enabled) }
                    if !stale.isEmpty {
                        HStack(spacing: 8) {
                            Text("Herdr on \(stale.joined(separator: ", ")) needs an update.").font(.callout).fixedSize(horizontal: false, vertical: true)
                            Button("Update Herdr", action: updateCore).buttonStyle(.appleSecondary).controlSize(.small).disabled(state.isBusy || locked)
                        }
                    }
                }.frame(maxWidth: .infinity, alignment: .leading)
                HStack(spacing: 8) {
                    if state.isBusy { ProgressView().controlSize(.small) }
                    else if state.installable != nil { Button("Update", action: update).buttonStyle(.appleProminent).disabled(locked) }
                    else if good {
                        FactChip(text: "Up to date", symbol: "checkmark.circle.fill", tone: .good)
                            .accessibilityLabel("Up to date")
                    } else if warns {
                        Button("Retry", action: check).buttonStyle(.appleSecondary).controlSize(.small).disabled(locked)
                        Image(systemName: "exclamationmark.triangle.fill").font(.system(size: 17)).foregroundStyle(AppColor.caution).accessibilityLabel("Needs attention")
                    }
                    Menu {
                        Button("Check Again", action: check)
                        if state.reached {
                            Button("Update Herdr Core", action: updateCore)
                            if canGoBack, let from = state.bridge?.version { Button("Go Back from Workspace \(from)", action: goBack) }
                        }
                    } label: { Image(systemName: "ellipsis.circle").font(.system(size: 16)) }
                        .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize().disabled(state.isBusy || locked).accessibilityLabel("More for \(server.name)")
                }
            }
        }
    }

    private var good: Bool {
        switch state.phase { case .upToDate, .updated: true; default: false }
    }
    private var warns: Bool {
        switch state.phase { case .manual, .failed, .rolledBack, .unreachable: true; default: false }
    }

    /// "Workspace 0.2.0 · Herdr Core 0.1.21", with whichever of the two the server told.
    static func versions(_ state: HerdrServerUpdate) -> String? {
        let parts = [state.bridge.map { "Workspace \($0.version)" }, state.coreVersion.map { "Herdr Core \($0)" }].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// Review updates from the sidebar or from the header when the sidebar is hidden.
struct ReviewUpdatesButton: View {
    var compact = false
    @ObservedObject var notice: UpdateNotice = .shared
    @EnvironmentObject private var store: AppStore
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        if let detail = notice.sidebarDetail {
            let queued = notice.manualCheckQueued
            let title = queued ? "Update check queued" : "Review updates"
            Button {
                store.settingsDestination = .pane(.updates)
                openSettings()
            } label: {
                if compact {
                    Label("Updates", systemImage: queued ? "clock" : "arrow.down.to.line")
                        .font(.caption.weight(.semibold)).foregroundStyle(.tint)
                        .padding(.horizontal, 7).frame(height: 24)
                        .background(.tint.opacity(0.16), in: Capsule())
                        .fixedSize()
                } else {
                    HStack(spacing: 10) {
                        Image(systemName: queued ? "clock" : "arrow.down.to.line")
                            .font(.system(size: 15, weight: .bold))
                            .foregroundStyle(.primary)
                            .frame(width: 30, height: 30)
                            .background(.tint.opacity(0.28), in: Circle())
                        VStack(alignment: .leading, spacing: 2) {
                            Text(title).font(.headline)
                            Text(detail).font(.subheadline)
                        }
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                        Spacer(minLength: 0)
                        Image(systemName: "chevron.right").font(.caption.weight(.bold))
                            .foregroundStyle(.secondary)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.tint.opacity(0.16), in: .rect(cornerRadius: 12))
                    .overlay { RoundedRectangle(cornerRadius: 12).strokeBorder(.tint.opacity(0.55)) }
                    .contentShape(.rect(cornerRadius: 12))
                }
            }
            .buttonStyle(.plain)
            .help("\(title), \(detail)")
            .accessibilityLabel("\(title), \(detail)")
            .accessibilityHint("Opens Software Update in Settings")
            .padding(.horizontal, compact ? 0 : SidebarMetrics.listInset)
            .padding(.vertical, compact ? 0 : 6)
        }
    }
}
