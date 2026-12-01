import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var store: MobileStore
    @State private var confirmsDisconnect = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Server") {
                    LabeledContent("Address", value: store.address)
                    if let version = store.serverVersion { LabeledContent("Workspace server", value: version) }
                    LabeledContent("Bots", value: "\(store.bots.count)")
                }
                Section {
                    Button("Disconnect", role: .destructive) { confirmsDisconnect = true }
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
