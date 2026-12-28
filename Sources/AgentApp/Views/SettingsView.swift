import SwiftUI

/// Settings: one window, its panes listed at the left as System Settings lists them (`SettingsLayout.groups`), with a
/// search over every setting above them. It opens on General.
struct SettingsView: View {
    @EnvironmentObject private var store: AppStore
    @State private var pane = SettingsLayout.Pane.general
    @State private var serverAIsRequest: HerdrServer?
    @State private var serverPartRequest: HerdrSettingsSection.Part?
    @State private var query: String
    @State private var found: SettingsLayout.Entry.ID?
    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    @ObservedObject private var updateNotice = UpdateNotice.shared

    /// `query` (renders) opens Settings on a search.
    init(query: String = "") { _query = State(initialValue: query) }

    private var searching: Bool { query.contains { !$0.isWhitespace } }

    var body: some View {
        Group {
            if store.isSetupPreview {
                WorkspaceStatus(title: SimpleCopy.previewOff, symbol: "gearshape").padding().frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                NavigationSplitView {
                    VStack(spacing: 0) {
                        FrameSearchField(prompt: L10n.tr("Search settings"), text: $query)
                            .padding(.horizontal, 10).padding(.vertical, 8)
                        if searching { results } else { panes }
                    }
                    .background(AppColor.sidebar)
                    .navigationSplitViewColumnWidth(min: 208, ideal: 220, max: 260)
                } detail: {
                    detail
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .background(AppColor.panel)
                        // The pane names itself in its header; the window says which window it is.
                        .navigationTitle(L10n.tr("Settings"))
                }
            }
        }
        .frame(minWidth: 760, idealWidth: 860, minHeight: 420, idealHeight: 640)
        .background(AppColor.panel)
        .tint(AppTheme.accentColor(for: accent))
        .onChange(of: store.settingsDestination, initial: true) { showRequestedDestination() }
        .onChange(of: found) { _, id in
            if let id, let entry = SettingsLayout.entries.first(where: { $0.id == id }) { show(entry.destination) }
        }
        .onChange(of: query) { found = nil }
        .onChange(of: pane, initial: true) { UIInteractionLog.shared.noteSettingsPane(pane) }
        .chromeProbe("settings_root")
    }

    private var panes: some View {
        List(selection: $pane) {
            ForEach(Array(SettingsLayout.groups.enumerated()), id: \.offset) { _, group in
                if let title = group.title {
                    Section {
                        ForEach(group.panes) { item in sidebarRow(item) }
                    } header: {
                        Text(L10n.tr(title))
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
    }

    /// Choosing a result, with the mouse or the arrow keys, shows its pane and keeps the list.
    @ViewBuilder private var results: some View {
        let entries = SettingsLayout.search(query)
        if entries.isEmpty {
            FrameStateView(kind: .empty, symbol: "magnifyingglass", title: L10n.tr("No results"),
                           detail: L10n.tr("Nothing matches “%@”.", query))
        } else {
            List(entries, selection: $found) { entry in
                HStack(spacing: 9) {
                    SymbolTile(symbol: entry.home.icon, colour: entry.home.colour, size: 22)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(L10n.tr(entry.title)).font(.system(size: 13)).lineLimit(2)
                        Text(entry.place).font(.caption).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                    }
                }
                .padding(.vertical, 3)
                .accessibilityElement(children: .combine)
            }
            .listStyle(.sidebar)
            .scrollContentBackground(.hidden)
        }
    }

    @ViewBuilder private var detail: some View {
        switch pane {
        case .general, .appearance, .notifications:
            SettingsSimplePane(pane: pane).id(pane)
        case .servers:
            SettingsPageContainer(title: pane.title) {
                SettingsAccountPane(serverAIsRequest: $serverAIsRequest, serverPartRequest: $serverPartRequest)
            }
        case .fleetNotes:
            let server = store.theHerdrServer
            SettingsPageContainer(title: pane.title, subtitle: "Shared workspace notes visible to every bot on its next turn.") {
                HerdrFleetNotesSection(server: server)
                    // A changed endpoint may keep the same server ID. Clear the editor in that case too.
                    .id(server)
            }
        case .vault:
            HerdrVaultSettings()
        case .updates:
            SettingsPageContainer(title: pane.title) { SoftwareUpdatePane() }
        case .whatsNew:
            WhatsNewPane()
        case .about:
            SettingsPageContainer(title: pane.title) {
                SettingsSectionCard { UpdateCheckRow() }
                SettingsAboutPane()
            }
        }
    }

    private func sidebarRow(_ item: SettingsLayout.Pane) -> some View {
        HStack(spacing: 9) {
            SymbolTile(symbol: item.icon, colour: item.colour, size: 22)
            Text(item.title)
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
        query = ""
        show(requested)
    }

    private func show(_ destination: SettingsLayout.Destination) {
        switch destination {
        case .pane(let destination):
            serverAIsRequest = nil
            serverPartRequest = nil
            pane = destination
        case .serverAIs(let server):
            guard store.theHerdrServer == server else { return }
            serverAIsRequest = server
            pane = .servers
        case .serverPart(let part):
            serverPartRequest = part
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
