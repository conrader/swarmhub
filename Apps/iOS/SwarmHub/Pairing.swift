import Foundation

/// The QR code SwarmHub for Mac shows in Settings → Servers: `swarmhub://connect?v=1&address=…&token=…`.
struct Pairing: Equatable, Sendable {
    let address: URL
    let token: String

    init?(_ text: String) {
        guard let parts = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              parts.scheme?.lowercased() == "swarmhub", parts.host?.lowercased() == "connect" else { return nil }
        let value = { (name: String) in parts.queryItems?.first { $0.name == name }?.value }
        guard value("v") == "1", let typed = value("address"), let address = WorkspaceAPI.address(typed),
              let token = value("token"), token.count == 64, token.allSatisfy(\.isHexDigit) else { return nil }
        self.address = address
        self.token = token
    }
}
