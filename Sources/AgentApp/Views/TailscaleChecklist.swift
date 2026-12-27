import SwiftUI

/// Where Tailscale is got and set up. The iPhone reaches a server through it, and a fresh Mac has none of it.
enum TailscaleGuide {
    static let download = URL(string: "https://tailscale.com/download")!
    static let iPhone = URL(string: "https://tailscale.com/download/ios")!
    static let admin = URL(string: "https://login.tailscale.com/admin/dns")!

    static var title: String { L10n.tr("What you need first") }
    static var downloadTitle: String { L10n.tr("Download Tailscale") }
    static var iPhoneTitle: String { L10n.tr("Get it for iPhone") }
    static var adminTitle: String { L10n.tr("Open admin console") }
    static var iPhoneNote: String { L10n.tr("Your iPhone needs the Tailscale app, signed in to the same account.") }
    static var serverNote: String { L10n.tr("Not on Tailscale yet?") }

    struct Step: Identifiable, Equatable {
        let id: Int
        let text: String
        let button: String
        let url: URL
    }

    /// What a person does once, in order, before the phone can reach `server`.
    static func steps(for server: HerdrServer) -> [Step] {
        [
            Step(id: 1,
                 text: server.kind == .local ? L10n.tr("Install Tailscale on this Mac and sign in.") : L10n.tr("Install Tailscale on %@ and sign in.", server.name),
                 button: downloadTitle, url: download),
            Step(id: 2, text: L10n.tr("Install Tailscale on your iPhone and sign in to the same account."), button: iPhoneTitle, url: iPhone),
            Step(id: 3, text: L10n.tr("Turn on MagicDNS and HTTPS certificates in the Tailscale admin console."), button: adminTitle, url: admin),
        ]
    }
}

/// The steps with a button each. They stay until the server has an address for the phone.
struct TailscaleChecklist: View {
    let server: HerdrServer

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(TailscaleGuide.title).font(.callout.weight(.medium))
            ForEach(TailscaleGuide.steps(for: server)) { step in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(verbatim: "\(step.id).").font(.callout.monospacedDigit()).foregroundStyle(.secondary)
                    Text(step.text).font(.callout).fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 8)
                    Link(step.button, destination: step.url).font(.callout).fixedSize()
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// One line with one link, where Tailscale is only one of the ways or only one part is missing. The iPhone app's
/// notes (`PhoneAppGuide`) look the same.
struct TailscaleNote: View {
    let text: String
    let button: String
    let url: URL

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(text).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true)
            Link(button, destination: url).fixedSize()
            Spacer(minLength: 0)
        }
        .font(.callout)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
