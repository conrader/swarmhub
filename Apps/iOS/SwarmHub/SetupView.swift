import SwiftUI

/// Where the workspace server is and its access token. The token is kept in this iPhone's Keychain.
struct SetupView: View {
    @EnvironmentObject private var store: MobileStore
    @State private var address = ""
    @State private var token = ""
    @State private var problem: String?
    @State private var checking = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 10) {
                        AgentMark(color: "purple", size: 56)
                        Text("Connect to your workspace").font(.title2.bold())
                        Text("SwarmHub on iPhone talks to the same workspace server as SwarmHub for Mac: your bots, their chats, missions and the approvals waiting for you.")
                            .font(.subheadline).foregroundStyle(.secondary)
                    }.padding(.vertical, 6)
                }
                Section {
                    TextField("https://serwer.tailnet.ts.net:8444", text: $address)
                        .textContentType(.URL).keyboardType(.URL).autocorrectionDisabled().textInputAutocapitalization(.never)
                        .accessibilityIdentifier("setup.address")
                    SecureField("Access token", text: $token)
                        .textContentType(.password).autocorrectionDisabled().textInputAutocapitalization(.never)
                        .accessibilityIdentifier("setup.token")
                } header: { Text("Server") } footer: {
                    Text("The server listens only on its own machine. Reach it through Tailscale: on the server run `tailscale serve --bg --https=8444 http://127.0.0.1:8787`, add that address to SWARMHUB_REMOTE_HOSTS, and keep Tailscale on on this iPhone. The token is SWARMHUB_ACCESS_TOKEN of the server.")
                }
                if let problem {
                    Section { Label(problem, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
                }
                Section {
                    Button {
                        checking = true
                        Task {
                            problem = await store.connect(address: address, token: token)
                            checking = false
                        }
                    } label: {
                        HStack { Text(checking ? "Checking…" : "Connect"); Spacer(); if checking { ProgressView() } }
                    }
                    .disabled(checking || address.isEmpty || token.isEmpty)
                    .accessibilityIdentifier("setup.connect")
                }
            }
            .navigationTitle("SwarmHub")
        }
    }
}
