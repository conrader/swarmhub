import SwiftUI

struct SettingsView: View {
    @Environment(MobileStore.self) private var store
    @State private var confirmsDisconnect = false

    var body: some View {
        NavigationStack {
            Form {
                Section(L10n.tr("Server")) {
                    LabeledContent {
                        Text(store.address)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    } label: {
                        Label(L10n.tr("Address"), systemImage: "server.rack")
                    }
                    if let version = store.serverVersion {
                        LabeledContent {
                            Text(version).foregroundStyle(.secondary)
                        } label: {
                            Label(L10n.tr("Workspace server"), systemImage: "cpu")
                        }
                    }
                    LabeledContent {
                        Text("\(store.bots.count)")
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    } label: {
                        Label(L10n.tr("Bots"), systemImage: "bubble.left.and.bubble.right")
                    }
                }
                Section {
                    NavigationLink {
                        MobileIntegrationsView(connection: store.connectionID)
                    } label: {
                        Label(L10n.tr("Integrations"), systemImage: "link")
                    }
                    .accessibilityIdentifier("settings.integrations")
                } footer: { Text(L10n.tr("Gmail, Google Drive, Google Calendar, and messaging accounts your bots can use.")) }
                Section(L10n.tr("Security")) {
                    NavigationLink {
                        MobileVaultView(connection: store.connectionID)
                    } label: {
                        HStack {
                            Label(L10n.tr("Vault"), systemImage: "lock.shield.fill")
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
                    Button(role: .destructive) { confirmsDisconnect = true } label: {
                        Label(L10n.tr("Disconnect"), systemImage: "rectangle.portrait.and.arrow.right")
                    }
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
