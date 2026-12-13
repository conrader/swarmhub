import SwiftUI
import UserNotifications

/// Settings → General holds your profile, appearance, concurrent replies, and notifications.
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

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
                you
                SettingsPersonSection()
                appearanceGroup
                SettingBlock(title: "Finished helpers", detail: "Choose which helper conversations stay in the sidebar. Their replies remain available in session history.") {
                    VStack(alignment: .leading, spacing: 8) {
                        Toggle("Automatically hide finished helpers", isOn: Binding(get: { store.autoHideFinishedHelpers }, set: store.setAutoHideFinishedHelpers))
                        if store.autoHideFinishedHelpers {
                            let mins = store.autoHideFinishedHelpersMinutes
                            Stepper(
                                value: Binding(get: { store.autoHideFinishedHelpersMinutes }, set: store.setAutoHideFinishedHelpersMinutes),
                                in: AppStore.autoHideFinishedHelpersMinutesRange
                            ) {
                                HStack {
                                    Text("Hide after")
                                    Spacer()
                                    Text(mins == 0 ? "Immediately" : "\(mins) min").monospacedDigit()
                                }
                            }
                            .frame(maxWidth: 360)
                            .accessibilityLabel("Hide finished helpers after minutes")
                            .accessibilityValue(mins == 0 ? "Immediately" : "\(mins) minutes")
                        }
                        if store.hasRemovedSidebarHelpers {
                            Button("Restore manually removed helpers") { store.restoreSidebarHelpers() }
                        }
                    }
                }
                concurrentReplies
                DisclosureGroup("Recent errors") {
                    if store.recentErrors.isEmpty { WorkspaceStatus(title: "No dismissed alerts.", symbol: "bell") }
                    ForEach(store.recentErrors) { entry in
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Text(entry.date.formatted(date: .abbreviated, time: .standard))
                                if let id = entry.botID {
                                    Text(store.bots.first { $0.id == id }?.name ?? "Removed bot")
                                }
                            }.font(.caption).foregroundStyle(.secondary)
                            Text(entry.reason.explanation)
                        }.frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                NotificationPreference(level: notificationLevelBinding)
                SettingBlock(title: "Anonymous usage statistics",
                             detail: "Off by default. When enabled, SwarmHub sends one daily count with app version, macOS version, CPU architecture, and coarse provider buckets—never prompts, bot names, paths, IP addresses, or identifiers.") {
                    VStack(alignment: .leading, spacing: 8) {
                        Toggle("Share anonymous daily usage counts", isOn: $anonymousUsageStats)
                            .onChange(of: anonymousUsageStats) { _, enabled in
                                if enabled { AnonymousUsageStats.sendIfEnabled(store: store) }
                            }
                        DisclosureGroup("View exact data sent") {
                            Text(AnonymousUsageStats.previewJSON(from: store))
                                .font(.system(.caption, design: .monospaced))
                                .textSelection(.enabled)
                                .padding(10)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Color.primary.opacity(0.08), lineWidth: 1))
                        }
                        .font(.caption)
                    }
                }
            }
            .padding(24)
            .frame(maxWidth: ReadingMetrics.width, alignment: .leading)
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

    private var concurrentReplies: some View {
        let defaults = TurnLimits()
        return SettingBlock(title: "Concurrent replies",
                            detail: "By default, up to \(defaults.perConnection) replies run per server and \(defaults.total) across all servers, with extra messages waiting in the queue.") {
            VStack(spacing: 8) {
                replyLimitStepper("Per server", limit: Binding(get: { store.turnLimits.perConnection }, set: store.setPerConnectionTurnLimit))
                replyLimitStepper("All servers combined", limit: Binding(get: { store.turnLimits.total }, set: store.setTotalTurnLimit))
            }.frame(maxWidth: 360)
        }
    }

    private func replyLimitStepper(_ title: String, limit: Binding<Int>) -> some View {
        Stepper(value: limit, in: TurnLimits.range) {
            HStack {
                Text(title)
                Spacer()
                Text("\(limit.wrappedValue)").monospacedDigit()
            }
        }
        .accessibilityLabel(title)
        .accessibilityValue("\(limit.wrappedValue)")
    }

    /// Your initial as the sidebar shows it, your name typed beside it, and "About you" beneath.
    private var you: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack(alignment: .center, spacing: 14) {
                Text(UserIdentity.initial(of: accountName)).font(.system(size: 24, weight: .bold)).foregroundStyle(AppColor.onAccent)
                    .frame(width: 56, height: 56).background(Circle().fill(.tint)).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 4) {
                    TextField(SimpleCopy.yourName, text: $accountName, prompt: Text(UserIdentity.fallback()))
                        .textFieldStyle(.plain).font(WorkspaceType.title).padding(.vertical, 6).padding(.horizontal, 10).frame(maxWidth: 300)
                        .focused($focusedField, equals: .name)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
                        .editorOutline(focused: focusedField == .name, corner: 9).accessibilityLabel(SimpleCopy.yourName)
                    Text(SimpleCopy.yourNameCaption).font(.callout).foregroundStyle(AppColor.secondaryText).padding(.leading, 2)
                }
            }
            SettingBlock(title: AboutYouCopy.title, detail: AboutYouCopy.detail) {
                TextEditor(text: Binding(get: { aboutYou }, set: { aboutYou = String($0.prefix(HerdrAboutYou.limit)) }))
                    .focused($focusedField, equals: .about)
                    .font(.system(size: ReadingMetrics.typeSize)).scrollContentBackground(.hidden).padding(8).frame(height: 96)
                    .editorOutline(focused: focusedField == .about, corner: 10)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous)).accessibilityLabel(AboutYouCopy.title)
                    .overlay(alignment: .topLeading) {
                        if aboutYou.isEmpty { Text(AboutYouCopy.prompt).foregroundStyle(AppColor.mark).accessibilityHidden(true).padding(.horizontal, 13).padding(.vertical, 8).allowsHitTesting(false) }
                    }
                Text(AboutYouCopy.count(aboutYou.count)).font(.caption).foregroundStyle(AppColor.secondaryText).monospacedDigit()
            }
        }
    }

    /// The theme as three small windows to pick from, the app icon that goes with it, the accent as swatches, and how
    /// much the avatars move.
    private var appearanceGroup: some View {
        VStack(alignment: .leading, spacing: 18) {
            GroupHeading(title: SimpleCopy.appearance)
            HStack(alignment: .top, spacing: 14) {
                ForEach([("Light", SimpleCopy.light), ("Dark", SimpleCopy.dark), ("System", SimpleCopy.system)], id: \.0) { value, name in
                    ThemeTile(value: value, name: name, selected: appearance == value) { appearance = value }
                }
            }.accessibilityElement(children: .contain).accessibilityLabel(SimpleCopy.theme)
            SettingBlock(title: SimpleCopy.appIcon, detail: SimpleCopy.appIconCaption) {
                SegmentedChoice(title: SimpleCopy.appIcon, options: [("Light", SimpleCopy.light), ("Dark", SimpleCopy.dark)], selection: $appIcon).frame(maxWidth: 220)
            }
            SettingBlock(title: SimpleCopy.accent, detail: SimpleCopy.accentCaption) {
                HStack(spacing: 10) {
                    ForEach(AppTheme.accentNames, id: \.self) { name in
                        Button { accent = name } label: {
                            Circle().fill(AppTheme.accentColor(for: name)).frame(width: 22, height: 22)
                                .overlay { if accent == name { Image(systemName: "checkmark").font(.system(size: 11, weight: .heavy)).foregroundStyle(AppColor.onAccent) } }
                                .padding(3).overlay { Circle().strokeBorder(accent == name ? AnyShapeStyle(AppTheme.accentColor(for: name)) : AnyShapeStyle(.clear), lineWidth: 2.5) }
                        }.buttonStyle(.plain).help(name).accessibilityLabel(name).accessibilityAddTraits(accent == name ? .isSelected : [])
                    }
                }
            }
            SettingBlock(title: "Avatar motion", detail: motion.preference.caption) {
                SegmentedChoice(title: "Avatar motion", options: AvatarMotionPreference.allCases.map { ($0, $0.title) }, selection: $motion.preference).frame(maxWidth: 320)
            }
            let selectedDockMode = DockIconMode.from(rawValue: dockIconModeRaw)
            SettingBlock(title: "Dock icon", detail: selectedDockMode.detail) {
                Picker("Dock icon", selection: $dockIconModeRaw) {
                    ForEach(DockIconMode.allCases) { mode in
                        Text(mode.label).tag(mode.rawValue)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(maxWidth: 320, alignment: .leading)
                .accessibilityLabel("Dock icon")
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
        VStack(alignment: .leading, spacing: 6) {
            SettingBlock(title: SimpleCopy.notifications, detail: available ? level.caption : SimpleCopy.notifyNeedsApp) {
                SegmentedChoice(
                    title: SimpleCopy.notifications,
                    options: NotificationLevel.allCases.map { ($0, $0.shortTitle) },
                    selection: $level
                )
                .frame(maxWidth: 360)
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
                Text(problem ?? "macOS is blocking notifications. Allow notifications for SwarmHub in System Settings.")
                    .font(.callout).foregroundStyle(.secondary)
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
                        .disabled(requesting)
                    }
                    Button("Open macOS Notification Settings") {
                        if let url = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
                            ExternalLink.open(url)
                        }
                    }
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
        HStack(alignment: .center, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text("\(AppConstants.name) \(info.version)" + (info.build.map { " (\($0))" } ?? "")).accessibilityLabel("\(SimpleCopy.version) \(info.version)")
                Text(notice.line ?? SimpleCopy.autoCheckCaption).font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Button(notice.line == nil ? SimpleCopy.checkForUpdates : SimpleCopy.showUpdates) { store.settingsDestination = .pane(.updates) }
        }
    }
}
