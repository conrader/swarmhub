import SwiftUI

struct SettingsView: View {
    @Environment(MobileStore.self) private var store
    @State private var confirmsDisconnect = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Server") {
                    LabeledContent {
                        Text(store.address)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    } label: {
                        Label("Address", systemImage: "server.rack")
                    }
                    if let version = store.serverVersion {
                        LabeledContent {
                            Text(version).foregroundStyle(.secondary)
                        } label: {
                            Label("Workspace server", systemImage: "cpu")
                        }
                    }
                    LabeledContent {
                        Text("\(store.bots.count)")
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    } label: {
                        Label("Bots", systemImage: "bubble.left.and.bubble.right")
                    }
                }
                Section("Security") {
                    NavigationLink {
                        MobileVaultView(connection: store.connectionID)
                    } label: {
                        HStack {
                            Label("Vault", systemImage: "lock.shield.fill")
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
                        Label("Disconnect", systemImage: "rectangle.portrait.and.arrow.right")
                    }
                } footer: { Text("Removes the address and the access token from this iPhone. Nothing changes on the server.") }
                Section("About") {
                    LabeledContent("Version", value: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "")
                    LabeledContent("Build", value: Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "")
                }
            }
            .navigationTitle("Settings")
            .confirmationDialog("Disconnect from this server?", isPresented: $confirmsDisconnect) {
                Button("Disconnect", role: .destructive) { store.disconnect() }
            }
        }
    }
}
