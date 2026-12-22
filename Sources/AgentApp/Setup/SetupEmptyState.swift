import SwiftUI

/// The main window's empty detail, under the app's own mark: "Meet your first bot" with Set up and the sample link
/// while nothing real is connected, so Skip is never a dead end; otherwise "Who do you want to talk to?".
struct SetupEmptyState: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    var body: some View {
        if FirstRun.hasRealAgents(store.bots) {
            VStack(spacing: 10) {
                SetupAppMark(size: 64).accessibilityHidden(true).padding(.bottom, 4)
                Text(SimpleCopy.chooseTitle).font(.title2.bold()).accessibilityAddTraits(.isHeader)
                Text(SimpleCopy.chooseDetail).foregroundStyle(.secondary)
            }.frame(maxWidth: .infinity, maxHeight: .infinity).background(AppColor.chat)
        } else {
            VStack(spacing: 16) {
                VStack(spacing: 10) {
                    SetupAppMark(size: 84).accessibilityHidden(true).padding(.bottom, 4)
                    Text(SimpleCopy.emptyTitle).font(.system(size: 26, weight: .bold)).accessibilityAddTraits(.isHeader)
                    Text(SimpleCopy.herdrEmptyDetail).foregroundStyle(.secondary).multilineTextAlignment(.center)
                        .frame(maxWidth: 400)
                }

                VStack(alignment: .leading, spacing: 10) {
                    featureRow(symbol: "laptopcomputer", colour: AppColor.clay, title: SetupCopy.herdrLocalTitle, detail: WizardCopy.localDetail)
                    featureRow(symbol: "icloud.fill", colour: AppColor.sky, title: ManagedHosting.cloudTitle, detail: ManagedHosting.cloudDetail)
                    featureRow(symbol: "sparkles", colour: AppColor.plum, title: WizardCopy.aiTitle, detail: WizardCopy.aiReadyNote)
                    featureRow(symbol: "app.connected.to.app.below.fill", colour: AppColor.sage, title: WizardCopy.integrationsDiscoveryTitle, detail: WizardCopy.integrationsDiscoveryDetail)
                }
                .appleCard(padding: 14)
                .frame(maxWidth: 420)

                VStack(spacing: 10) {
                    SetupStartButton(configured: store.herdrConfigured) { store.openSetup(openWindow: openWindow) }
                        .defaultAppStorage(store.defaults)
                    HStack(spacing: 14) {
                        Button("Bring my Grok bot") { store.openSetup(openWindow: openWindow, forGrok: true) }
                        Button(SetupCopy.sampleLink) { store.loadSamples() }.buttonStyle(.plain).foregroundStyle(.tint)
                    }
                }
                .padding(.top, 4)
            }.padding(40).frame(maxWidth: .infinity, maxHeight: .infinity).background(AppColor.chat)
        }
    }

    private func featureRow(symbol: String, colour: Color, title: String, detail: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            SymbolTile(symbol: symbol, colour: colour, size: 28)
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.callout.weight(.semibold))
                Text(detail).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .combine)
    }
}

/// The main window stays mounted while the setup window chooses or clears a route.
struct SetupStartButton: View {
    @AppStorage(FirstRun.routeKey) private var route: HerdrServer.Kind?
    let configured: Bool
    let action: () -> Void

    var body: some View {
        Button(!configured && route != nil ? WizardCopy.resumeTitle : SimpleCopy.emptySetUp, action: action)
            .buttonStyle(.appleProminent).controlSize(.large)
    }
}
