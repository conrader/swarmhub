import SwiftUI

struct SettingsView: View {
    @Environment(MobileStore.self) private var store
    @State private var confirmsDisconnect = false

    var body: some View {
        NavigationStack {
            Form {
                Section(L10n.tr("Server")) {
                    LabeledContent(L10n.tr("Address"), value: store.address)
                    if let version = store.serverVersion { LabeledContent(L10n.tr("Workspace server"), value: version) }
                    LabeledContent(L10n.tr("Bots"), value: "\(store.bots.count)")
                }
                Section(L10n.tr("Security")) {
                    NavigationLink {
                        MobileVaultView(connection: store.connectionID)
                    } label: {
                        HStack {
                            Label(L10n.tr("Vault"), systemImage: "lock.shield")
                            Spacer()
                            if !store.vaultRequests.isEmpty {
                                Text("\(store.vaultRequests.count)")
                                    .font(.caption.bold())
                                    .foregroundStyle(.white)
                                    .padding(.horizontal, 7)
                                    .padding(.vertical, 2)
                                    .background(.tint, in: Capsule())
                            }
                        }
                    }
                    .accessibilityIdentifier("settings.vault")
                }
                Section {
                    Button(L10n.tr("Disconnect"), role: .destructive) { confirmsDisconnect = true }
                } footer: { Text(L10n.tr("Removes the address and the access token from this iPhone. Nothing changes on the server.")) }
                Section(L10n.tr("About")) {
                    LabeledContent(L10n.tr("Version"), value: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "")
                    LabeledContent(L10n.tr("Build"), value: Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "")
                }
            }
            .navigationTitle(L10n.tr("Settings"))
            .confirmationDialog(L10n.tr("Disconnect from this server?"), isPresented: $confirmsDisconnect) {
                Button(L10n.tr("Disconnect"), role: .destructive) { store.disconnect() }
            }
        }
    }
}
