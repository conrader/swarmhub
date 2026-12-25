import SwarmHubCore
import SwarmHubUI
import SwiftUI

struct IntegrationLogo: View {
    let provider: IntegrationProvider
    var size: CGFloat = 48

    private var sharedProvider: MobileIntegrationProvider {
        MobileIntegrationProvider(rawValue: provider.rawValue) ?? .gmail
    }

    var body: some View {
        SharedIntegrationLogo(provider: sharedProvider, size: size)
    }
}
