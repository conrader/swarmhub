import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

/// What the iPhone app reads from the pairing QR code: the server's phone address and its access key.
enum PhonePairing {
    static let scheme = "swarmhub"
    static let servePort = 8444

    /// Local and SSH servers can be configured directly from Settings → Servers; address-only servers use manual setup.
    static func canAutoSetup(_ server: HerdrServer) -> Bool {
        server.kind == .local || server.kind == .ssh
    }

    /// `swarmhub://connect?v=1&address=https%3A%2F%2Fhost%3A8444&token=…`
    static func link(host: String, token: String) -> String? {
        let trimmed = host.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty, !token.isEmpty else { return nil }
        var parts = URLComponents()
        parts.scheme = scheme
        parts.host = "connect"
        parts.queryItems = [.init(name: "v", value: "1"), .init(name: "address", value: "https://" + trimmed), .init(name: "token", value: token)]
        return parts.url?.absoluteString
    }

    static func serveCommand(for server: HerdrServer) -> String {
        let port = server.kind == .address ? "<server-port>" : String(server.port)
        return "tailscale serve --bg --https=\(servePort) http://127.0.0.1:\(port)"
    }

    static func image(_ text: String, scale: CGFloat = 10) -> NSImage? {
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(text.utf8)
        filter.correctionLevel = "M"
        guard let output = filter.outputImage?.transformed(by: .init(scaleX: scale, y: scale)),
              let cgImage = CIContext().createCGImage(output, from: output.extent) else { return nil }
        return NSImage(cgImage: cgImage, size: NSSize(width: output.extent.width / 2, height: output.extent.height / 2))
    }
}

/// How the app gets onto an iPhone. It has no App Store or public TestFlight link yet; when it has one, `install`
/// and the words change here. The server refuses browsers on its Tailscale address (`remote_client` in main.rs), so
/// Safari is no way around the app; alerts through ntfy need neither.
enum PhoneAppGuide {
    static let install = URL(string: "https://github.com/conrader/swarmhub/blob/main/Apps/iOS/README.md#install-it-on-your-iphone")!
    static let ntfy = URL(string: "https://docs.ntfy.sh/subscribe/phone/")!

    static var installNote: String {
        L10n.tr("Install %@ for iPhone first. It isn’t on the App Store or TestFlight yet, so you build it yourself with Xcode on a Mac.", AppConstants.name)
    }
    static var installTitle: String { L10n.tr("How to install it") }
    /// Names the card below this one by the title it shows.
    static var alertsNote: String {
        L10n.tr("Without Xcode, your iPhone can still get alerts: enter an ntfy topic address under “%@” and subscribe to the topic in the ntfy app.",
                L10n.tr("Alerts when SwarmHub is closed"))
    }
    static var ntfyTitle: String { L10n.tr("Get ntfy") }
    static var addressNote: String { L10n.tr("This address is for the app. It doesn’t open in Safari.") }
}

/// State and transitions for Settings → Servers → Connect your iPhone.
@MainActor final class PhonePairingModel: ObservableObject {
    @Published private(set) var hosts: [String]?
    @Published var selectedHost = ""
    @Published var shown = false
    @Published private(set) var loadProblem: String?
    @Published private(set) var checking = false
    @Published private(set) var settingUp = false
    @Published private(set) var setupProgress: String?
    @Published private(set) var setupProblem: String?
    @Published private(set) var setupNote: String?
    @Published var showManualInstructions = false

    var loadWorkspace: (@MainActor () async throws -> HerdrClient.Workspace)?
    var enableAccess: (@MainActor (@MainActor (String) -> Void) async throws -> String)?

    func reset() {
        hosts = nil
        selectedHost = ""
        shown = false
        loadProblem = nil
        checking = false
        settingUp = false
        setupProgress = nil
        setupProblem = nil
        setupNote = nil
        showManualInstructions = false
    }

    func load() async {
        guard !checking, let loadWorkspace else { return }
        checking = true
        defer { checking = false }
        do {
            let workspace = try await loadWorkspace()
            try Task.checkCancellation()
            // An older server omits remoteHosts and contributes no row.
            hosts = workspace.remoteHosts
            if let hosts, !hosts.contains(selectedHost) {
                selectedHost = hosts.first ?? ""
            } else if hosts == nil {
                selectedHost = ""
            }
            loadProblem = nil
        } catch {
            guard !Task.isCancelled else { return }
            loadProblem = L10n.tr("Couldn’t load iPhone pairing. %@", error.localizedDescription)
        }
    }

    func enable() async {
        guard !settingUp, !checking, let enableAccess, let loadWorkspace else { return }
        settingUp = true
        setupProgress = "Setting up iPhone access…"
        setupProblem = nil
        setupNote = nil
        defer {
            settingUp = false
            setupProgress = nil
        }
        do {
            let configuredHost = try await enableAccess { [weak self] step in
                self?.setupProgress = step
            }
            try Task.checkCancellation()
            setupProgress = "Reloading iPhone pairing…"
            let workspace = try await loadWorkspace()
            try Task.checkCancellation()
            let updatedHosts = workspace.remoteHosts
            hosts = updatedHosts
            loadProblem = nil
            if let updatedHosts, !updatedHosts.isEmpty {
                selectedHost = updatedHosts.first { $0.caseInsensitiveCompare(configuredHost) == .orderedSame }
                    ?? updatedHosts.first ?? ""
                setupNote = "iPhone access is enabled at https://\(selectedHost). Click Show QR code when ready to scan."
            } else {
                selectedHost = ""
                setupProblem = "Configured Tailscale Serve for \(configuredHost), but the server did not report it yet. Restart the workspace service and click Check again, or check the manual instructions below."
            }
        } catch {
            guard !Task.isCancelled else { return }
            setupProblem = error.localizedDescription
        }
    }
}

/// Settings → Servers: a QR code the iPhone app scans to connect to this server. It holds the access key, so it
/// stays hidden until asked for and hides again by itself.
struct PhonePairingBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @StateObject private var model = PhonePairingModel()

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.hosts != nil || model.loadProblem != nil {
                SettingsSectionCard(
                    title: L10n.tr("Connect your iPhone"),
                    subtitle: L10n.tr("Scan the QR code with your iPhone’s Camera or in %@ for iPhone. The iPhone reaches %@ through Tailscale.", AppConstants.name, server.name)
                ) {
                    if let problem = model.loadProblem {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(problem).font(.callout).foregroundStyle(AppColor.caution)
                            Button("Retry") { Task { await model.load() } }
                                .buttonStyle(.appleSecondary)
                                .controlSize(.small)
                                .disabled(model.checking)
                        }
                    } else if let hosts = model.hosts {
                        VStack(alignment: .leading, spacing: 10) {
                            TailscaleNote(text: PhoneAppGuide.installNote, button: PhoneAppGuide.installTitle, url: PhoneAppGuide.install)
                            TailscaleNote(text: PhoneAppGuide.alertsNote, button: PhoneAppGuide.ntfyTitle, url: PhoneAppGuide.ntfy)
                            pairingControls(hosts)
                        }
                    }
                }
                .padding(.top, SettingsMetrics.sectionSpacing)
            }
        }
        .task(id: server.id) {
            model.reset()
            configureModel()
            guard store.launchWorkEnabled else { return }
            await model.load()
        }
    }

    private func configureModel() {
        let store = self.store
        let server = self.server
        model.loadWorkspace = {
            try await store.herdrClient(for: server).workspace()
        }
        if PhonePairing.canAutoSetup(server) {
            model.enableAccess = { progress in
                try await store.enablePhonePairing(on: server, progress: progress)
            }
        } else {
            model.enableAccess = nil
        }
    }

    @ViewBuilder private func pairingControls(_ hosts: [String]) -> some View {
        if hosts.isEmpty {
            VStack(alignment: .leading, spacing: 10) {
                if PhonePairing.canAutoSetup(server) {
                    Text("Turn on Tailscale Serve so your iPhone can reach \(server.name) over your private Tailscale network.")
                        .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    TailscaleChecklist(server: server)
                    HStack(spacing: 10) {
                        Button(L10n.tr("Enable iPhone access")) {
                            Task { await model.enable() }
                        }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(model.settingUp || model.checking)
                        if model.settingUp {
                            ProgressView().controlSize(.small)
                        }
                    }
                    if let progress = model.setupProgress {
                        Text(progress)
                            .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                    if let setupProblem = model.setupProblem {
                        Text(setupProblem)
                            .font(.callout).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                } else {
                    Text("This server is connected by address, so SwarmHub can’t configure Tailscale on it automatically.")
                        .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    TailscaleChecklist(server: server)
                    HStack(spacing: 10) {
                        Button(model.checking ? "Checking…" : "Check again") {
                            Task { await model.load() }
                        }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(model.checking)
                        if model.checking {
                            ProgressView().controlSize(.small)
                        }
                    }
                }
                manualInstructionsDisclosure
            }
        } else {
            VStack(alignment: .leading, spacing: 10) {
                if let note = model.setupNote {
                    Text(note).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true)
                }
                if hosts.count > 1 {
                    Picker("Address", selection: $model.selectedHost) { ForEach(hosts, id: \.self) { Text($0).tag($0) } }.fixedSize()
                }
                if model.shown {
                    VStack(alignment: .leading, spacing: 10) {
                        qrCode(token: store.herdrToken(for: server))
                        Button(L10n.tr("Hide QR code")) { model.shown = false }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                    }
                    .task {
                        do { try await Task.sleep(for: .seconds(120)) } catch { return }
                        model.shown = false
                    }
                } else {
                    Button(L10n.tr("Show QR code")) { model.shown = true }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
                TailscaleNote(text: TailscaleGuide.iPhoneNote, button: TailscaleGuide.iPhoneTitle, url: TailscaleGuide.iPhone)
            }
        }
    }

    private var manualInstructionsDisclosure: some View {
        let command = PhonePairing.serveCommand(for: server)
        return QuietFold(title: "Manual instructions", isOpen: $model.showManualInstructions) {
            VStack(alignment: .leading, spacing: 6) {
                Text("On the server, run:").font(.callout)
                if server.kind == .address {
                    Text("Replace <server-port> with the workspace service port on the server.").font(.callout)
                }
                Text(verbatim: command)
                    .font(.system(.callout, design: .monospaced))
                    .textSelection(.enabled)
                    .padding(8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                Text("Then add SWARMHUB_REMOTE_HOSTS=<server>.<tailnet>.ts.net:\(PhonePairing.servePort) to the workspace service and restart it.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 8) {
                    Button("Copy command") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(command, forType: .string)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    if PhonePairing.canAutoSetup(server) {
                        Button(model.checking ? "Checking…" : "Check again") {
                            Task { await model.load() }
                        }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(model.checking || model.settingUp)
                    }
                }
            }
        }
    }

    @ViewBuilder private func qrCode(token: String) -> some View {
        if let link = PhonePairing.link(host: model.selectedHost, token: token), let image = PhonePairing.image(link) {
            HStack(alignment: .top, spacing: 16) {
                Image(nsImage: image).interpolation(.none).resizable().frame(width: 200, height: 200)
                    .padding(8).background(.white, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityLabel("QR code to connect your iPhone to \(server.name)")
                VStack(alignment: .leading, spacing: 8) {
                    Text("https://\(model.selectedHost)").font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                    Text(PhoneAppGuide.addressNote).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true)
                    Label(L10n.tr("The QR code holds this server’s access key. Anyone who scans it can control your bots."), systemImage: "exclamationmark.shield")
                        .font(.callout).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                }
            }
        } else {
            let problem = token.isEmpty ? "Save an access key for this server to show its QR code." : "Couldn’t create a QR code for this address."
            Text(problem).font(.callout).foregroundStyle(.orange)
        }
    }
}
