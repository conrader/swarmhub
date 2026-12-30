#if os(macOS)
import AppKit
import SwarmHubCore
import SwiftUI
import Testing
@testable import SwarmHubUI

private struct SampleTransport: SwarmHubHTTPTransport {
    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let grants = (1...12).map { #"{"bot_name":"Bot \#($0)","access":"read"}"# }.joined(separator: ",")
        let json = switch endpoint.path {
        case let path where path.contains("/gmail/"):
            """
            {"oauth_mode":"broker","vault_configured":true,"accounts":[
            {"id":"a1","email":"person@example.com","can_send":true,"last_error":"Google sign-in expired.","grants":[\(grants)]},
            {"id":"a2","email":"team@example.com","can_send":false,"enabled":false,"grants":[]}]}
            """
        case let path where path.hasSuffix("/contacts"):
            #"{"contacts":[{"id":"c1","phone":"48555666777","label":"Sample","may_wake":true,"may_send":true,"status":"request"},{"id":"c2","phone":"48555666778","label":"Second","may_wake":true,"may_send":false,"status":"approved"}]}"#
        case let path where path.hasSuffix("/qr"):
            #"{"account_id":"w1","status":"pairing","qr":"sample"}"#
        case let path where path.contains("/whatsapp/"):
            #"{"bridge_ready":true,"bots":["Bot 1"],"accounts":[{"id":"w1","label":"Office","status":"connected","jid":"1","chat_count":4,"message_count":90,"purpose":"bot","owner_bot_name":"Bot 1","contact_policy":"approved_only","contact_requests":1,"grants":[]}]}"#
        default:
            #"{"oauth_mode":"broker","vault_configured":true,"bots":[],"accounts":[]}"#
        }
        return SwarmHubHTTPResponse(data: Data(json.utf8), statusCode: 200)
    }
}

private struct GitHubSampleTransport: SwarmHubHTTPTransport {
    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let json = """
        {"drafts":[{"id":"d1","account_id":"g1","account_login":"sample-user","bot_name":"Bot 1","repo_id":1,
        "repo_full_name":"sample/one","repo_private":false,"action":"pr_create","title":"Add a sample","body":"What changed",
        "base":"main","head":"sample-branch","payload_digest":"x","expected_head_sha":"0123456789abcdef","status":"pending",
        "created_ms":1,"updated_ms":2}]}
        """
        return SwarmHubHTTPResponse(data: Data(json.utf8), statusCode: 200)
    }
}

/// Lays the phone screens out in light, dark and large text; saves pictures when SWARMHUB_RENDER_DIR is set.
@MainActor @Suite(.serialized) struct IntegrationsRenderTests {
    @Test(arguments: [false, true]) func gitHubSheetsAndCardsLayOut(_ dark: Bool) async throws {
        let backend = SwarmHubIntegrationsClient(transport: GitHubSampleTransport())
        let store = GitHubDraftStore(backend: backend)
        await store.load()
        let draft = try #require(store.drafts.first)
        try render("github-draft", height: 520, dark: dark) { GitHubDraftCard(draft: draft, store: store) }
        try render("github-token", height: 640, dark: dark) {
            GitHubSignInSheet(model: GitHubSignInModel(backend: backend) {}, appReady: false, installURL: nil)
        }
        try render("github-repositories", height: 520, dark: dark) {
            GitHubRepoPickerSheet(
                botName: "Bot 1",
                grant: MobileIntegrationBotGrant(botName: "Bot 1", access: .read, repos: [AllowedRepo(id: 1, fullName: "sample/one")]),
                load: { GitHubRepoListing(repos: [GitHubRepository(id: 1, fullName: "sample/one", isPrivate: true)]) },
                save: { _ in nil }
            )
        }
    }

    private func render(_ name: String, height: CGFloat, dark: Bool, @ViewBuilder _ view: () -> some View) throws {
        let size = CGSize(width: 390, height: height)
        let host = NSHostingView(rootView: view()
            .frame(width: size.width, height: size.height)
            .background(dark ? Color.black : Color.white)
            .environment(\.colorScheme, dark ? .dark : .light))
        host.frame = CGRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: host.frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.3))
        let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let png = try #require(bitmap.representation(using: .png, properties: [:]))
        #expect(png.count > 10_000, "\(name) looks empty")
        if let folder = ProcessInfo.processInfo.environment["SWARMHUB_RENDER_DIR"] {
            try png.write(to: URL(fileURLWithPath: folder).appendingPathComponent("\(name).png"))
        }
    }

    @Test func qrCodeNeedsAPayload() {
        #expect((WhatsAppLinkView.qrImage("sample")?.width ?? 0) > 100)
        #expect(WhatsAppLinkView.qrImage("  \n ") == nil)
    }

    @Test func listDetailAndBotAccessRender() async throws {
        let model = IntegrationsViewModel(
            backend: SwarmHubIntegrationsClient(transport: SampleTransport()),
            extraBotNames: (1...50).map { "Bot \($0)" }
        )
        await model.loadAll()
        #expect(model.allAccounts.count == 3)
        for dark in [false, true] {
            let suffix = dark ? "dark" : "light"
            try render("integrations-list-\(suffix)", height: 1500, dark: dark) {
                MobileIntegrationsListContent(viewModel: model, onSelectAccount: { _ in }, onConnectGoogle: { _, _ in })
            }
            try render("integrations-detail-\(suffix)", height: 1000, dark: dark) {
                MobileIntegrationDetailContent(
                    viewModel: model, provider: .gmail, accountID: "a1",
                    onReconnectGoogle: { _, _ in }, onManageBotAccess: { _ in })
            }
            try render("whatsapp-number-\(suffix)", height: 1700, dark: dark) {
                MobileIntegrationDetailContent(
                    viewModel: model, provider: .whatsapp, accountID: "w1",
                    onReconnectGoogle: { _, _ in }, onManageBotAccess: { _ in })
            }
            try render("whatsapp-add-and-link-\(suffix)", height: 1100, dark: dark) {
                VStack {
                    WhatsAppAddNumberForm(
                        bots: ["Bot 1", "Bot 2"], numbers: model.accounts(for: .whatsapp).compactMap(\.whatsApp),
                        onCancel: {}, create: { _ in })
                    WhatsAppLinkView(backend: SwarmHubIntegrationsClient(transport: SampleTransport()), accountID: "w1")
                }
            }
            try render("integrations-bots-\(suffix)", height: 800, dark: dark) {
                MobileBotAccessContent(viewModel: model, provider: .gmail, accountID: "a1")
            }
        }
    }
}
#endif
