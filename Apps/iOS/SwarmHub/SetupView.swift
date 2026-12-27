import SwiftUI

/// Where the workspace server is and its access key. Kept in this iPhone's Keychain.
struct SetupView: View {
    @Environment(MobileStore.self) private var store
    @State private var address = ""
    @State private var token = ""
    @State private var problem: String?
    @State private var checking = false
    @State private var scanning = false
    @State private var showManual = false
    @State private var showTailscaleHelp = false

    private var trimmedAddress: String { address.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var trimmedToken: String { token.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var addressValidationHint: String? {
        guard !trimmedAddress.isEmpty else { return nil }
        let lower = trimmedAddress.lowercased()
        if !(lower.hasPrefix("https://") || lower.hasPrefix("http://")) {
            return "Include https:// (or http://) at the start of the address."
        }
        guard let url = URL(string: trimmedAddress), let host = url.host, !host.isEmpty else {
            return "Enter a valid server address, such as https://server.tailnet.ts.net:8444."
        }
        return nil
    }

    private var canConnectManually: Bool {
        !checking && !trimmedAddress.isEmpty && !trimmedToken.isEmpty && addressValidationHint == nil
    }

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
                    Button {
                        problem = nil
                        scanning = true
                    } label: {
                        HStack {
                            Label(L10n.tr("Scan the QR code from your Mac"), systemImage: "qrcode.viewfinder")
                                .font(.headline)
                            Spacer()
                            if checking && !showManual { ProgressView() }
                        }
                        .padding(.vertical, 4)
                    }
                    .disabled(checking)
                    .accessibilityIdentifier("setup.scan")
                } header: {
                    Text(L10n.tr("Recommended"))
                } footer: {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(L10n.tr("In SwarmHub for Mac: Settings → Servers → Connect your iPhone → Show QR code."))
                    }
                }

                if let problem {
                    Section {
                        VStack(alignment: .leading, spacing: 6) {
                            Label(problem, systemImage: "exclamationmark.triangle.fill")
                                .foregroundStyle(.orange)
                            Text("Make sure your Mac or server is online and Tailscale is connected on this iPhone, then try again.")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.vertical, 2)
                    }
                }

                Section {
                    DisclosureGroup(L10n.tr("Or enter it yourself"), isExpanded: $showManual) {
                        TextField("https://server.tailnet.ts.net:8444", text: $address)
                            .textContentType(.URL).keyboardType(.URL).autocorrectionDisabled().textInputAutocapitalization(.never)
                            .accessibilityIdentifier("setup.address")
                        SecureField(L10n.tr("Access key"), text: $token)
                            .textContentType(.password).autocorrectionDisabled().textInputAutocapitalization(.never)
                            .accessibilityIdentifier("setup.token")
                        if let hint = addressValidationHint {
                            Label(hint, systemImage: "info.circle")
                                .font(.footnote)
                                .foregroundStyle(.orange)
                        }
                        Button {
                            connectManually()
                        } label: {
                            HStack {
                                Text(checking ? L10n.tr("Checking…") : L10n.tr("Connect"))
                                Spacer()
                                if checking { ProgressView() }
                            }
                        }
                        .disabled(!canConnectManually)
                        .accessibilityIdentifier("setup.connect")
                    }
                } footer: {
                    if showManual {
                        VStack(alignment: .leading, spacing: 6) {
                            Button(showTailscaleHelp ? "Hide Tailscale setup tip" : "Show Tailscale setup tip") {
                                showTailscaleHelp.toggle()
                            }
                            .font(.footnote)
                            if showTailscaleHelp {
                                Text(L10n.tr("The server listens only on its own machine. Reach it through Tailscale: on the server run `tailscale serve --bg --https=8444 http://127.0.0.1:8787`, add that address to SWARMHUB_REMOTE_HOSTS, and keep Tailscale on on this iPhone. The access key is SWARMHUB_ACCESS_TOKEN of the server."))
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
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

    private func connectManually() {
        guard canConnectManually else { return }
        problem = nil
        checking = true
        let cleanAddress = trimmedAddress
        let cleanToken = trimmedToken
        Task {
            problem = await store.connect(address: cleanAddress, token: cleanToken)
            checking = false
        }
    }

    private func pair(_ pairing: Pairing) {
        address = pairing.address.absoluteString
        token = pairing.token
        problem = nil
        checking = true
        Task {
            problem = await store.connect(address: address, token: token)
            if problem != nil { showManual = true }
            checking = false
        }
    }
}
