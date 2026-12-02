import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

/// What the iPhone app reads from the pairing QR code: the server's phone address and its access token.
enum PhonePairing {
    static let scheme = "swarmhub"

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
        return "tailscale serve --bg --https=8444 http://127.0.0.1:\(port)"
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

/// Settings → Servers: a QR code the iPhone app scans to connect to this server. It holds the access token, so it
/// stays hidden until asked for and hides again by itself.
struct PhonePairingBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @State private var hosts: [String]?
    @State private var host = ""
    @State private var shown = false
    @State private var problem: String?
    @State private var attempt = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if hosts != nil || problem != nil {
                SettingBlock(title: "Connect your iPhone",
                             detail: "Scan this with the iPhone's Camera or in SwarmHub for iPhone. The phone reaches \(server.name) through Tailscale.") {
                    if let problem {
                        Text(problem).font(.callout).foregroundStyle(.orange)
                        Button("Retry") { attempt += 1 }
                    } else if let hosts {
                        pairingControls(hosts)
                    }
                }
                .padding(.top, AppleMetrics.groupSpacing)
            }
        }
        .task(id: server.id) {
            hosts = nil
            host = ""
            shown = false
            problem = nil
            guard store.launchWorkEnabled else { return }
            do {
                let workspace = try await store.herdrClient(for: server).workspace()
                try Task.checkCancellation()
                // An older server omits remoteHosts and contributes no row.
                hosts = workspace.remoteHosts
                host = hosts?.first ?? ""
            } catch {
                guard !Task.isCancelled else { return }
                problem = "Couldn’t load phone pairing. \(error.localizedDescription)"
            }
        }
        .id(attempt) // Retry mounts a fresh workspace task.
    }

    @ViewBuilder private func pairingControls(_ hosts: [String]) -> some View {
        if hosts.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("This server doesn't allow a phone address yet. On the server, run:").font(.callout)
                if server.kind == .address { Text("Replace <server-port> with the workspace service port on the server.").font(.callout) }
                Text(verbatim: PhonePairing.serveCommand(for: server))
                    .font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                Text("then add SWARMHUB_REMOTE_HOSTS=<server>.<tailnet>.ts.net:8444 to the workspace service and restart it.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        } else {
            if hosts.count > 1 {
                Picker("Address", selection: $host) { ForEach(hosts, id: \.self) { Text($0).tag($0) } }.fixedSize()
            }
            if shown {
                VStack(alignment: .leading, spacing: 8) {
                    qrCode(token: store.herdrToken(for: server))
                    Button("Hide code") { shown = false }
                }
                .task {
                    do { try await Task.sleep(for: .seconds(120)) } catch { return }
                    shown = false
                }
            } else {
                Button("Show QR code") { shown = true }
            }
        }
    }

    @ViewBuilder private func qrCode(token: String) -> some View {
        if let link = PhonePairing.link(host: host, token: token), let image = PhonePairing.image(link) {
            HStack(alignment: .top, spacing: 16) {
                Image(nsImage: image).interpolation(.none).resizable().frame(width: 200, height: 200)
                    .padding(8).background(.white, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityLabel("QR code to connect the iPhone app to \(server.name)")
                VStack(alignment: .leading, spacing: 8) {
                    Text("https://\(host)").font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                    Label("The code holds this server's access token. Anyone who scans it can run your agents.", systemImage: "exclamationmark.shield")
                        .font(.callout).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                }
            }
        } else {
            let problem = token.isEmpty ? "Save an access key for this server to show its QR code." : "Couldn’t create a QR code for this address."
            Text(problem).font(.callout).foregroundStyle(.orange)
        }
    }
}
