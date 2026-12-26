import SwiftUI
import UserNotifications

/// The three panes about this app and you: General (profile, helpers and replies, privacy), Appearance, Notifications.
struct SettingsSimplePane: View {
    @EnvironmentObject private var store: AppStore
    @AppStorage("appearance") private var appearance = AppTheme.defaultPreference; @AppStorage("accent") private var accent = AppTheme.defaultAccent
    @AppStorage(AppIconAppearance.preferenceKey) private var appIcon = AppIconAppearance.defaultPreference
    @AppStorage(DockIconMode.preferenceKey) private var dockIconModeRaw = DockIconMode.defaultMode.rawValue
    @AppStorage(NotificationLevel.preferenceKey) private var notificationLevelRaw = ""
    @AppStorage(NotificationLevel.legacyEnabledKey) private var legacyNotifications = false
    @AppStorage(AnonymousUsageStats.enabledKey) private var anonymousUsageStats = false
    @AppStorage(UserIdentity.key) private var accountName = ""
    @AppStorage(AppStore.aboutYouKey) private var aboutYou = ""
    private enum ProfileField { case name, about }
    @FocusState private var focusedField: ProfileField?
    @ObservedObject private var motion = AvatarMotionSettings.shared

    var pane = SettingsLayout.Pane.general

    var body: some View {
        SettingsPageContainer(title: pane.title) {
            switch pane {
            case .appearance: appearanceGroup
            case .notifications:
                notificationsCard
                recentErrorsCard
            default:
                you
                SettingsPersonSection()
                helpersAndConcurrencyCard
                privacyCard
            }
        }
    }

    private var helpersAndConcurrencyCard: some View {
        let defaults = TurnLimits()
        return SettingsSectionCard(
            title: "Helpers & concurrency",
            subtitle: "Control sidebar cleanup for finished helpers and how many replies run in parallel."
        ) {
            VStack(alignment: .leading, spacing: 0) {
                SettingsControlRow(
                    title: "Automatically hide finished helpers",
                    detail: "Choose which helper conversations stay in the sidebar. Their replies remain available in session history."
                ) {
                    Toggle(
                        "Automatically hide finished helpers",
                        isOn: Binding(get: { store.autoHideFinishedHelpers }, set: store.setAutoHideFinishedHelpers)
                    )
                    .labelsHidden()
                    .toggleStyle(.appleSwitch)
                    .accessibilityLabel("Automatically hide finished helpers")
                }

                if store.autoHideFinishedHelpers {
                    let mins = store.autoHideFinishedHelpersMinutes
                    SettingsRowDivider()
                    SettingsControlRow(title: "Hide after") {
                        HStack(spacing: 10) {
                            Text(mins == 0 ? "Immediately" : "\(mins) min")
                                .font(.body.weight(.medium))
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                            Stepper(
                                "",
                                value: Binding(get: { store.autoHideFinishedHelpersMinutes }, set: store.setAutoHideFinishedHelpersMinutes),
                                in: AppStore.autoHideFinishedHelpersMinutesRange
                            )
                            .labelsHidden()
                            .accessibilityLabel("Hide finished helpers after minutes")
                            .accessibilityValue(mins == 0 ? "Immediately" : "\(mins) minutes")
                        }
                    }
                }

                if store.hasRemovedSidebarHelpers {
                    HStack {
                        Spacer()
                        Button("Restore manually removed helpers") { store.restoreSidebarHelpers() }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                    }
                    .padding(.top, 10)
                }

                SettingsRowDivider()

                VStack(alignment: .leading, spacing: 10) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Concurrent replies")
                            .font(.body.weight(.medium))
                            .accessibilityAddTraits(.isHeader)
                        Text("By default, up to \(defaults.perConnection) replies run per server and \(defaults.total) across all servers, with extra messages waiting in the queue.")
                            .font(.callout)
                            .foregroundStyle(AppColor.secondaryText)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    replyLimitStepper("Per server", limit: Binding(get: { store.turnLimits.perConnection }, set: store.setPerConnectionTurnLimit))
                    replyLimitStepper("All servers combined", limit: Binding(get: { store.turnLimits.total }, set: store.setTotalTurnLimit))
                }
            }
        }
    }

    private var notificationsCard: some View {
        SettingsSectionCard {
            NotificationPreference(level: notificationLevelBinding)
        }
    }

    private var privacyCard: some View {
        SettingsSectionCard(title: "Privacy") {
            VStack(alignment: .leading, spacing: 0) {
                SettingsControlRow(
                    title: "Share anonymous daily usage counts",
                    detail: "Off by default. Sends one daily count with app version, macOS version, CPU architecture, and coarse provider buckets—never prompts, bot names, paths, IP addresses, or identifiers.",
                    alignment: .top
                ) {
                    Toggle("Share anonymous daily usage counts", isOn: $anonymousUsageStats)
                        .labelsHidden()
                        .toggleStyle(.appleSwitch)
                        .accessibilityLabel("Share anonymous daily usage counts")
                        .onChange(of: anonymousUsageStats) { _, enabled in
                            if enabled { AnonymousUsageStats.sendIfEnabled(store: store) }
                        }
                }

                DisclosureGroup("View exact data sent") {
                    Text(AnonymousUsageStats.previewJSON(from: store))
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(Color.primary.opacity(0.08), lineWidth: 1))
                        .padding(.top, 6)
                }
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .padding(.top, 10)

            }
        }
    }

    private var recentErrorsCard: some View {
        SettingsSectionCard {
            VStack(alignment: .leading, spacing: 0) {
                DisclosureGroup {
                    if store.recentErrors.isEmpty {
                        HStack(spacing: 8) {
                            Image(systemName: "bell.slash")
                                .foregroundStyle(.secondary)
                                .accessibilityHidden(true)
                            Text("No dismissed alerts.")
                                .font(.callout)
                                .foregroundStyle(AppColor.secondaryText)
                        }
                        .padding(.top, 8)
                    } else {
                        VStack(alignment: .leading, spacing: 8) {
                            ForEach(store.recentErrors) { entry in
                                VStack(alignment: .leading, spacing: 3) {
                                    HStack(spacing: 6) {
                                        Text(entry.date.formatted(date: .abbreviated, time: .standard))
                                        if let id = entry.botID {
                                            Text("·")
                                            Text(store.bots.first { $0.id == id }?.name ?? "Removed bot")
                                        }
                                    }
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    Text(entry.reason.explanation)
                                        .font(.callout)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                .padding(10)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                        }
                        .padding(.top, 8)
                    }
                } label: {
                    HStack(spacing: 8) {
                        Text("Recent errors")
                            .font(.body.weight(.medium))
                        if !store.recentErrors.isEmpty {
                            FactChip(text: "\(store.recentErrors.count)", tone: .caution)
                        }
                    }
                }
            }
        }
    }

    private var notificationLevelBinding: Binding<NotificationLevel> {
        Binding(
            get: {
                if let level = NotificationLevel(rawValue: notificationLevelRaw) { return level }
                return NotificationLevel.current()
            },
            set: { newValue in
                notificationLevelRaw = newValue.rawValue
                legacyNotifications = newValue != .off
                NotificationLevel.save(newValue)
            }
        )
    }

    private func replyLimitStepper(_ title: String, limit: Binding<Int>) -> some View {
        HStack {
            Text(title)
                .font(.callout)
                .foregroundStyle(.secondary)
            Spacer()
            HStack(spacing: 10) {
                Text("\(limit.wrappedValue)")
                    .font(.body.weight(.medium))
                    .monospacedDigit()
                    .frame(minWidth: 24, alignment: .trailing)
                Stepper("", value: limit, in: TurnLimits.range)
                    .labelsHidden()
                    .accessibilityLabel(title)
                    .accessibilityValue("\(limit.wrappedValue)")
            }
        }
    }

    /// Your initial as the sidebar shows it, your name typed beside it, and "About you" beneath.
    private var you: some View {
        SettingsSectionCard(title: "Profile") {
            VStack(alignment: .leading, spacing: 0) {
                HStack(alignment: .center, spacing: 14) {
                    Text(UserIdentity.initial(of: accountName))
                        .font(.system(size: 22, weight: .bold))
                        .foregroundStyle(AppColor.onAccent)
                        .frame(width: 52, height: 52)
                        .background(Circle().fill(.tint))
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 4) {
                        TextField(SimpleCopy.yourName, text: $accountName, prompt: Text(UserIdentity.fallback()))
                            .textFieldStyle(.plain)
                            .font(.title3.weight(.semibold))
                            .padding(.vertical, 6)
                            .padding(.horizontal, 10)
                            .frame(maxWidth: 320)
                            .focused($focusedField, equals: .name)
                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .editorOutline(focused: focusedField == .name, corner: 8)
                            .accessibilityLabel(SimpleCopy.yourName)
                        Text(SimpleCopy.yourNameCaption)
                            .font(.caption)
                            .foregroundStyle(AppColor.secondaryText)
                            .padding(.leading, 2)
                    }
                    Spacer(minLength: 0)
                }

                SettingsRowDivider()

                VStack(alignment: .leading, spacing: 8) {
                    HStack(alignment: .firstTextBaseline) {
                        Text(AboutYouCopy.title)
                            .font(.body.weight(.medium))
                            .accessibilityAddTraits(.isHeader)
                        Spacer()
                        Text(AboutYouCopy.count(aboutYou.count))
                            .font(.caption)
                            .foregroundStyle(AppColor.secondaryText)
                            .monospacedDigit()
                    }
                    Text(AboutYouCopy.detail)
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                    TextEditor(text: Binding(get: { aboutYou }, set: { aboutYou = String($0.prefix(HerdrAboutYou.limit)) }))
                        .focused($focusedField, equals: .about)
                        .font(.system(size: 13.5))
                        .scrollContentBackground(.hidden)
                        .padding(8)
                        .frame(height: 92)
                        .editorOutline(focused: focusedField == .about, corner: 9)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
                        .accessibilityLabel(AboutYouCopy.title)
                        .overlay(alignment: .topLeading) {
                            if aboutYou.isEmpty {
                                Text(AboutYouCopy.prompt)
                                    .font(.system(size: 13.5))
                                    .foregroundStyle(AppColor.mark)
                                    .accessibilityHidden(true)
                                    .padding(.horizontal, 13)
                                    .padding(.vertical, 8)
                                    .allowsHitTesting(false)
                            }
                        }
                }
            }
        }
    }

    /// The theme as three small windows to pick from, the app icon that goes with it, the accent as swatches, and how
    /// much the avatars move.
    private var appearanceGroup: some View {
        let selectedDockMode = DockIconMode.from(rawValue: dockIconModeRaw)
        return SettingsSectionCard {
            VStack(alignment: .leading, spacing: 0) {
                VStack(alignment: .leading, spacing: 10) {
                    Text(SimpleCopy.theme)
                        .font(.body.weight(.medium))
                    HStack(alignment: .top, spacing: 16) {
                        ForEach([("Light", SimpleCopy.light), ("Dark", SimpleCopy.dark), ("System", SimpleCopy.system)], id: \.0) { value, name in
                            ThemeTile(value: value, name: name, selected: appearance == value) { appearance = value }
                        }
                    }
                    .accessibilityElement(children: .contain)
                    .accessibilityLabel(SimpleCopy.theme)
                }

                SettingsRowDivider()

                SettingsControlRow(title: SimpleCopy.appIcon, detail: SimpleCopy.appIconCaption) {
                    SegmentedChoice(title: SimpleCopy.appIcon, options: [("Light", SimpleCopy.light), ("Dark", SimpleCopy.dark)], selection: $appIcon)
                        .frame(width: 170)
                }

                SettingsRowDivider()

                SettingsControlRow(title: SimpleCopy.accent, detail: SimpleCopy.accentCaption) {
                    HStack(spacing: 8) {
                        ForEach(AppTheme.accentNames, id: \.self) { name in
                            Button { accent = name } label: {
                                Circle()
                                    .fill(AppTheme.accentColor(for: name))
                                    .frame(width: 20, height: 20)
                                    .overlay {
                                        if accent == name {
                                            Image(systemName: "checkmark")
                                                .font(.system(size: 10, weight: .heavy))
                                                .foregroundStyle(AppColor.onAccent)
                                        }
                                    }
                                    .padding(2.5)
                                    .overlay {
                                        Circle().strokeBorder(
                                            accent == name ? AnyShapeStyle(AppTheme.accentColor(for: name)) : AnyShapeStyle(.clear),
                                            lineWidth: 2
                                        )
                                    }
                            }
                            .buttonStyle(.plain)
                            .help(name)
                            .accessibilityLabel(name)
                            .accessibilityAddTraits(accent == name ? .isSelected : [])
                        }
                    }
                }

                SettingsRowDivider()

                SettingsControlRow(title: "Avatar motion", detail: motion.preference.caption) {
                    SegmentedChoice(title: "Avatar motion", options: AvatarMotionPreference.allCases.map { ($0, $0.title) }, selection: $motion.preference)
                        .frame(width: 300)
                }

                SettingsRowDivider()

                SettingsControlRow(title: "Dock icon", detail: selectedDockMode.detail) {
                    Picker("Dock icon", selection: $dockIconModeRaw) {
                        ForEach(DockIconMode.allCases) { mode in
                            Text(mode.label).tag(mode.rawValue)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(width: 200, alignment: .trailing)
                    .accessibilityLabel("Dock icon")
                }
            }
        }
    }
}

struct NotificationPreference: View {
    @Binding var level: NotificationLevel
    var available: Bool
    var status: () async -> UNAuthorizationStatus
    var request: () async throws -> Bool
    @State private var denied = false
    @State private var notDetermined = false
    @State private var problem: String?
    @State private var requesting = false
    @State private var revision = 0

    init(
        level: Binding<NotificationLevel>,
        available: Bool = Bundle.main.bundleIdentifier != nil,
        status: @escaping () async -> UNAuthorizationStatus = {
            await UNUserNotificationCenter.current().notificationSettings().authorizationStatus
        },
        request: @escaping () async throws -> Bool = {
            try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound])
        }
    ) {
        self._level = level
        self.available = available
        self.status = status
        self.request = request
    }

    init(
        enabled: Binding<Bool>,
        available: Bool = Bundle.main.bundleIdentifier != nil,
        status: @escaping () async -> UNAuthorizationStatus = {
            await UNUserNotificationCenter.current().notificationSettings().authorizationStatus
        },
        request: @escaping () async throws -> Bool = {
            try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound])
        }
    ) {
        self._level = Binding(
            get: { enabled.wrappedValue ? .criticalOnly : .off },
            set: { enabled.wrappedValue = $0 != .off }
        )
        self.available = available
        self.status = status
        self.request = request
    }

    private var isEnabled: Bool { level != .off }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            SettingsControlRow(
                title: SimpleCopy.notifications,
                detail: available ? level.caption : SimpleCopy.notifyNeedsApp,
                alignment: .top
            ) {
                SegmentedChoice(
                    title: SimpleCopy.notifications,
                    options: NotificationLevel.allCases.map { ($0, $0.shortTitle) },
                    selection: $level
                )
                .frame(width: 300)
                .disabled(requesting || !available)
                .onChange(of: level) { oldValue, newValue in
                    guard newValue != .off, oldValue == .off, available else { return }
                    requesting = true
                    Task {
                        defer { requesting = false }
                        do { denied = !(try await request()); problem = nil }
                        catch { problem = "Couldn’t request notification permission. " + error.localizedDescription }
                    }
                }
            }
            if isEnabled, denied || problem != nil {
                StatusCard(
                    kind: .warning,
                    title: problem ?? "macOS is blocking notifications.",
                    detail: problem == nil ? "Allow notifications for SwarmHub in System Settings." : nil
                ) {
                    HStack(spacing: 8) {
                        if notDetermined {
                            Button("Allow Notifications") {
                                requesting = true
                                Task {
                                    defer { requesting = false; revision += 1 }
                                    do {
                                        let granted = try await request()
                                        denied = !granted
                                        notDetermined = false
                                        problem = nil
                                    } catch {
                                        problem = "Couldn’t request notification permission. " + error.localizedDescription
                                    }
                                }
                            }
                            .buttonStyle(.appleProminent)
                            .controlSize(.small)
                            .disabled(requesting)
                        }
                        Button("Open macOS Notification Settings") {
                            if let url = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
                                ExternalLink.open(url)
                            }
                        }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                    }
                    .padding(.top, 4)
                }
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in revision += 1 }
        .task(id: revision) {
            guard available else { return }
            let actual = await status()
            guard !Task.isCancelled, !requesting else { return }
            denied = actual == .denied
            notDetermined = actual == .notDetermined
            if actual == .authorized || actual == .provisional { problem = nil }
            if actual == .notDetermined && isEnabled { problem = "Notification permission has not been granted." }
        }
    }
}

/// One theme as a small window: its sidebar, a message from each side and the accent, in that theme's own colours.
/// "System" shows both halves.
private struct ThemeTile: View {
    let value: String; let name: String; let selected: Bool; let pick: () -> Void
    var body: some View {
        Button(action: pick) {
            VStack(spacing: 6) {
                Group {
                    if value == "System" {
                        HStack(spacing: 0) { MiniWindow().environment(\.colorScheme, .light).frame(width: 60, alignment: .leading).clipped(); MiniWindow().environment(\.colorScheme, .dark).frame(width: 60, alignment: .trailing).clipped() }
                    } else {
                        MiniWindow().environment(\.colorScheme, value == "Dark" ? .dark : .light)
                    }
                }
                .frame(width: 120, height: 76).clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
                .overlay { RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(selected ? AnyShapeStyle(TintShapeStyle()) : AnyShapeStyle(AppColor.outline), lineWidth: selected ? 3 : 1) }
                // The chosen theme is ringed and ticked, like the wallpaper and appearance pickers of System Settings.
                .overlay(alignment: .bottomTrailing) { if selected { ChosenMark(selected: true, size: 20).overlay(Circle().strokeBorder(AppColor.panel, lineWidth: 1.5)).offset(x: 6, y: 6) } }
                Text(name).font(WorkspaceType.detail.weight(selected ? .semibold : .regular)).foregroundStyle(selected ? Color.primary : AppColor.secondaryText)
            }.contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityLabel(name).accessibilityAddTraits(selected ? [.isSelected, .isButton] : .isButton)
    }

    private struct MiniWindow: View {
        @Environment(\.colorScheme) private var scheme
        private func swatch(_ pair: Palette.Pair) -> Color {
            let rgb = Palette.rgb(pair, dark: scheme == .dark)
            return Color(.sRGB, red: rgb.red, green: rgb.green, blue: rgb.blue)
        }

        var body: some View {
            // The surfaces are resolved for the tile's own scheme, whatever the window around it is in.
            let sidebar = swatch(Palette.sidebar), chat = swatch(Palette.chat)
            let raised = swatch(Palette.selection), ink = swatch(Palette.graphite)
            HStack(spacing: 0) {
                VStack(alignment: .leading, spacing: 5) {
                    ForEach(0..<3, id: \.self) { index in
                        HStack(spacing: 3) { Circle().fill([AppColor.clay, AppColor.sage, AppColor.sky][index]).frame(width: 7, height: 7); Capsule().fill(ink.opacity(0.35)).frame(width: 16, height: 3) }
                    }
                    Spacer(minLength: 0)
                }.padding(6).frame(width: 38, alignment: .leading).frame(maxHeight: .infinity).background(sidebar)
                VStack(spacing: 5) {
                    Capsule().fill(TintShapeStyle().opacity(0.35)).frame(width: 34, height: 9).frame(maxWidth: .infinity, alignment: .trailing)
                    Capsule().fill(ink.opacity(0.3)).frame(width: 44, height: 4).frame(maxWidth: .infinity, alignment: .leading)
                    Capsule().fill(ink.opacity(0.3)).frame(width: 30, height: 4).frame(maxWidth: .infinity, alignment: .leading)
                    Spacer(minLength: 0)
                    RoundedRectangle(cornerRadius: 4).fill(raised).frame(height: 11)
                }.padding(7).frame(width: 82).frame(maxHeight: .infinity).background(chat)
            }.frame(width: 120, height: 76)
        }
    }
}

/// Settings → About: the version with what Software Update would say in one line, and Check for Updates, which opens
/// Software Update (the app, every server, its switches, and the one button when something is behind).
struct UpdateCheckRow: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject private var notice = UpdateNotice.shared
    private let info = AppBuildInfo.current()

    var body: some View {
        HStack(alignment: .center, spacing: 14) {
            AppIconMark(size: 46) {
                SymbolTile(symbol: "app.fill", colour: AppColor.sky, size: 42)
            }
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text("\(AppConstants.name) \(info.version)" + (info.build.map { " (\($0))" } ?? ""))
                        .font(.headline)
                        .accessibilityLabel("\(SimpleCopy.version) \(info.version)")
                    if notice.line != nil {
                        FactChip(text: "Update available", tone: .update)
                    }
                }
                Text(notice.line ?? SimpleCopy.autoCheckCaption)
                    .font(.callout)
                    .foregroundStyle(AppColor.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 10)
            if notice.line != nil {
                Button(SimpleCopy.showUpdates) { store.settingsDestination = .pane(.updates) }
                    .buttonStyle(.appleProminent)
            } else {
                Button(SimpleCopy.checkForUpdates) { store.settingsDestination = .pane(.updates) }
                    .buttonStyle(.appleSecondary)
            }
        }
    }
}
