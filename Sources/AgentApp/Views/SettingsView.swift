import SwiftUI

/// Settings: one window, its panes listed at the left as System Settings lists them (`SettingsLayout.Pane`). It
/// opens on General.
struct SettingsView: View {
    @EnvironmentObject private var store: AppStore
    @State private var pane = SettingsLayout.Pane.general
    @State private var serverAIsRequest: HerdrServer?
    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    @ObservedObject private var updateNotice = UpdateNotice.shared

    private static let sidebarGroups: [(title: String?, panes: [SettingsLayout.Pane])] = [
        (nil, [.general]),
        ("Workspace", [.servers, .fleetNotes, .vault]),
        ("Application", [.updates, .whatsNew, .about])
    ]

    var body: some View {
        Group {
            if store.isSetupPreview {
                WorkspaceStatus(title: SimpleCopy.previewOff, symbol: "gearshape").padding().frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                NavigationSplitView {
                    List(selection: $pane) {
                        ForEach(Array(Self.sidebarGroups.enumerated()), id: \.offset) { _, group in
                            if let title = group.title {
                                Section {
                                    ForEach(group.panes) { item in sidebarRow(item) }
                                } header: {
                                    Text(title)
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(AppColor.secondaryText)
                                }
                            } else {
                                ForEach(group.panes) { item in sidebarRow(item) }
                            }
                        }
                    }
                    .listStyle(.sidebar)
                    .scrollContentBackground(.hidden)
                    .background(AppColor.sidebar)
                    .navigationSplitViewColumnWidth(min: 196, ideal: 208, max: 236)
                } detail: {
                    Group {
                        switch pane {
                        case .general:
                            SettingsSimplePane()
                        case .servers:
                            ScrollViewReader { proxy in
                                ScrollView {
                                    VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
                                        SettingsAccountPane(serverAIsRequest: $serverAIsRequest)
                                    }
                                    .padding(SettingsMetrics.pagePadding)
                                    .frame(maxWidth: SettingsMetrics.maxContentWidth, alignment: .leading)
                                    .frame(maxWidth: .infinity, alignment: .center)
                                    .id(SettingsLayout.Pane.servers)
                                }
                                .onChange(of: serverAIsRequest, initial: true) { _, request in
                                    if request != nil { proxy.scrollTo(SettingsLayout.Pane.servers, anchor: .top) }
                                }
                            }
                        case .fleetNotes:
                            let server = store.theHerdrServer
                            SettingsPageContainer(
                                title: SettingsLayout.Pane.fleetNotes.rawValue,
                                subtitle: "Shared workspace notes visible to every bot on its next turn.",
                                symbol: SettingsLayout.Pane.fleetNotes.icon,
                                colour: SettingsLayout.Pane.fleetNotes.colour
                            ) {
                                HerdrFleetNotesSection(server: server)
                                    // A changed endpoint may keep the same server ID. Clear the editor in that case too.
                                    .id(server)
                            }
                        case .vault:
                            HerdrVaultSettings()
                        case .updates:
                            ScrollView {
                                SoftwareUpdatePane()
                                    .padding(SettingsMetrics.pagePadding)
                                    .frame(maxWidth: SettingsMetrics.maxContentWidth, alignment: .leading)
                                    .frame(maxWidth: .infinity, alignment: .center)
                            }
                        case .whatsNew:
                            WhatsNewPane()
                        case .about:
                            SettingsPageContainer(
                                title: SettingsLayout.Pane.about.rawValue,
                                subtitle: "Version, build details, diagnostics, and open-source licences.",
                                symbol: SettingsLayout.Pane.about.icon,
                                colour: SettingsLayout.Pane.about.colour
                            ) {
                                SettingsSectionCard {
                                    UpdateCheckRow()
                                }
                                SettingsAboutPane()
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(AppColor.panel)
                    .navigationTitle(pane.rawValue)
                }
            }
        }
        .frame(minWidth: 760, idealWidth: 860, minHeight: 420, idealHeight: 640)
        .background(AppColor.panel)
        .tint(AppTheme.accentColor(for: accent))
        .onChange(of: store.settingsDestination, initial: true) { showRequestedDestination() }
    }

    private func sidebarRow(_ item: SettingsLayout.Pane) -> some View {
        HStack(spacing: 9) {
            SymbolTile(symbol: item.icon, colour: item.colour, size: 22)
            Text(item.rawValue)
                .font(.system(size: 13, weight: pane == item ? .semibold : .regular))
                .lineLimit(1)
            Spacer(minLength: 4)
            if item == .updates, updateNotice.line != nil {
                Circle()
                    .fill(AppTheme.accentColor(for: accent))
                    .frame(width: 7, height: 7)
                    .accessibilityLabel("Update available")
            }
        }
        .padding(.vertical, 3)
        .tag(item)
    }
    private func showRequestedDestination() {
        guard let requested = store.settingsDestination else { return }
        store.settingsDestination = nil
        switch requested {
        case .pane(let destination):
            serverAIsRequest = nil
            pane = destination
        case .serverAIs(let server):
            guard store.theHerdrServer == server else { return }
            serverAIsRequest = server
            pane = .servers
        }
    }
}

/// Opens the Settings window at an explicit destination. A plain SettingsLink opens wherever Settings last was.
struct SettingsPaneButton: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openSettings) private var openSettings
    let title: String
    let destination: SettingsLayout.Destination

    init(title: String, pane: SettingsLayout.Pane) {
        self.init(title: title, destination: .pane(pane))
    }

    init(title: String, destination: SettingsLayout.Destination) {
        self.title = title
        self.destination = destination
    }

    var body: some View {
        Button(title) {
            store.settingsDestination = destination
            openSettings()
        }
    }
}
