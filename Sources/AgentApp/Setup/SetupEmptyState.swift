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

                VStack(spacing: 10) {
                    SetupStartButton(configured: store.herdrConfigured) { store.openSetup(openWindow: openWindow) }
                        .defaultAppStorage(store.defaults)
                    HStack(spacing: 14) {
                        Button(WizardCopy.bringGrok) { store.openSetup(openWindow: openWindow, forGrok: true) }.buttonStyle(.plain).foregroundStyle(.tint)
                        Button(SetupCopy.sampleLink) { store.loadSamples() }.buttonStyle(.plain).foregroundStyle(.tint)
                    }
                }
                .padding(.top, 4)
            }.padding(40).frame(maxWidth: .infinity, maxHeight: .infinity).background(AppColor.chat)
        }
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
