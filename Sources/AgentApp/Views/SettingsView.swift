import SwiftUI

/// Settings: one window, its panes listed at the left as System Settings lists them (`SettingsLayout.Pane`). It
/// opens on General.
struct SettingsView: View {
    @EnvironmentObject private var store: AppStore
    @State private var pane = SettingsLayout.Pane.general
    @State private var serverAIsRequest: HerdrServer?
    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    var body: some View {
        Group {
            if store.isSetupPreview {
                Text(SimpleCopy.previewOff).foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                NavigationSplitView {
                    List(SettingsLayout.Pane.allCases, selection: $pane) { item in
                        Label { Text(item.rawValue) } icon: { SymbolTile(symbol: item.icon, colour: item.colour, size: 22) }.padding(.vertical, 3).tag(item)
                    }.navigationSplitViewColumnWidth(180)
                } detail: {
                    // General, Servers and Software Update lay their own groups out; About is a grouped form.
                    Group {
                        switch pane {
                        case .general: SettingsSimplePane()
                        case .servers:
                            ScrollViewReader { proxy in
                                ScrollView {
                                    SettingsAccountPane(serverAIsRequest: $serverAIsRequest)
                                        .padding(.horizontal, 28).padding(.vertical, 22)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .id(SettingsLayout.Pane.servers)
                                }
                                .onChange(of: serverAIsRequest, initial: true) { _, request in
                                    if request != nil { proxy.scrollTo(SettingsLayout.Pane.servers, anchor: .top) }
                                }
                            }
                        case .fleetNotes:
                            let server = store.theHerdrServer
                            ScrollView {
                                HerdrFleetNotesSection(server: server)
                                    // A changed endpoint may keep the same server ID. Clear the editor in that case too.
                                    .id(server)
                                    .padding(.horizontal, 28).padding(.vertical, 22)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        case .integrations:
                            ScrollView {
                                SettingsIntegrationsPane()
                                    .padding(.horizontal, 28).padding(.vertical, 22)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        case .vault: HerdrVaultSettings()
                        case .updates: ScrollView { SoftwareUpdatePane().padding(.horizontal, 28).padding(.vertical, 22).frame(maxWidth: .infinity, alignment: .leading) }
                        case .whatsNew: WhatsNewPane()
                        case .about: Form { Section { UpdateCheckRow() }; SettingsAboutPane() }.formStyle(.grouped)
                        }
                    }.navigationTitle(pane.rawValue)
                }
            }
        }
        .frame(width: 760, height: 560).background(AppColor.panel).tint(AppTheme.accentColor(for: accent))
        .onChange(of: store.settingsDestination, initial: true) { showRequestedDestination() }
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

private struct SettingsIntegrationsPane: View {
    var body: some View {
        VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
            GoogleDriveIntegrationSection()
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

private struct SettingsIntegrationsPane: View {
    var body: some View {
        VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
            GoogleDriveIntegrationSection()
        }
    }
}
