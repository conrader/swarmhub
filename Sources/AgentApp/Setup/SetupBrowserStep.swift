import SwiftUI

/// The one step after the wizard's last button, and an optional one: "Let your bots use a browser". The bots are saved
/// and the main bot's chat is open, so nothing waits for it. The setup is the one of Settings and of a bot's Desktop
/// tab (`BrowserBoxSetup`); it runs at the server and goes on when this window closes.
struct SetupBrowserStep: View {
    @ObservedObject var model: BrowserBoxSwitch
    let server: HerdrServer
    let store: AppStore
    let main: String

    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: WizardCopy.browserTitle, detail: WizardCopy.browserIntro(main)) {
                SymbolTile(symbol: "globe", colour: AppColor.sky, size: 60)
            }
            VStack(alignment: .leading, spacing: 14) {
                BrowserBoxSetup(model: model, server: server, store: store)
                BrowserBoxSwitchNotes(model: model)
            }
            .appleCard(padding: 14)
            .frame(maxWidth: AppleMetrics.column)
            if model.offersInSetupWindow, !model.settingUp {
                Text(WizardCopy.browserLaterNote).font(.callout).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
            }
        }
        .browserBoxRootfulQuestion(model)
        .browserBoxInstall(model, on: server, in: store)
    }
}

/// "Not now" while the browser is only offered or could not be set up; "Done" once it is on its way.
struct SetupBrowserFooter: View {
    @ObservedObject var model: BrowserBoxSwitch
    let close: () -> Void

    var body: some View {
        if model.offersInSetupWindow, !model.settingUp, !model.busy {
            Button(WizardCopy.browserLater, action: close).keyboardShortcut(.cancelAction)
        } else {
            Button(WizardCopy.browserDone, action: close).buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
        }
    }
}
