import SwiftUI

/// Where the workspace server is and its access token. The token is kept in this iPhone's Keychain.
struct SetupView: View {
    @Environment(MobileStore.self) private var store
    @State private var address = ""
    @State private var token = ""
    @State private var problem: String?
    @State private var checking = false
    @State private var scanning = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 10) {
                        AgentMark(color: "purple", size: 56)
                        Text(L10n.tr("Connect to your workspace")).font(.title2.bold())
                        Text(L10n.tr("SwarmHub on iPhone talks to the same workspace server as SwarmHub for Mac: your bots, their chats, missions and the approvals waiting for you."))
                            .font(.subheadline).foregroundStyle(.secondary)
                    }.padding(.vertical, 6)
                }
                Section {
                    Button { scanning = true } label: { Label(L10n.tr("Scan the code from your Mac"), systemImage: "qrcode.viewfinder") }
                        .accessibilityIdentifier("setup.scan")
                } footer: {
                    Text(L10n.tr("In SwarmHub for Mac: Settings → Servers → Connect your iPhone → Show QR code."))
                }
                Section {
                    TextField("https://serwer.tailnet.ts.net:8444", text: $address)
                        .textContentType(.URL).keyboardType(.URL).autocorrectionDisabled().textInputAutocapitalization(.never)
                        .accessibilityIdentifier("setup.address")
                    SecureField(L10n.tr("Access token"), text: $token)
                        .textContentType(.password).autocorrectionDisabled().textInputAutocapitalization(.never)
                        .accessibilityIdentifier("setup.token")
                } header: { Text(L10n.tr("Or enter it yourself")) } footer: {
                    Text(L10n.tr("The server listens only on its own machine. Reach it through Tailscale: on the server run `tailscale serve --bg --https=8444 http://127.0.0.1:8787`, add that address to SWARMHUB_REMOTE_HOSTS, and keep Tailscale on on this iPhone. The token is SWARMHUB_ACCESS_TOKEN of the server."))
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
                        HStack { Text(checking ? L10n.tr("Checking…") : L10n.tr("Connect")); Spacer(); if checking { ProgressView() } }
                    }
                    .disabled(checking || address.isEmpty || token.isEmpty)
                    .accessibilityIdentifier("setup.connect")
                }
            }
            .navigationTitle("SwarmHub")
            .sheet(isPresented: $scanning) {
                QRScannerView { pairing in pair(pairing) }
            }
            .onChange(of: store.pendingPairing) { _, pairing in
                if let pairing { store.pendingPairing = nil; pair(pairing) }
            }
            .onAppear {
                if let pairing = store.pendingPairing { store.pendingPairing = nil; pair(pairing) }
            }
        }
    }

    private func pair(_ pairing: Pairing) {
        address = pairing.address.absoluteString
        token = pairing.token
        checking = true
        Task {
            problem = await store.connect(address: address, token: token)
            checking = false
        }
    }
}
