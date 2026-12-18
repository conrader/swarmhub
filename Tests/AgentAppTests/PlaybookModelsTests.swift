import Foundation
import Testing
@testable import AgentApp

struct PlaybookModelsTests {
    private static let minimum = """
    {"slug":"s24","title":"S24","body_md":"## Steps","bot_id":"bot-1"}
    """

    @Test func decodesMinimalPlaybookAndPartialTriggers() throws {
        let decoder = JSONDecoder()
        let playbook = try decoder.decode(BotPlaybook.self, from: Data(Self.minimum.utf8))
        #expect(playbook.id == "bot-1:s24")
        #expect(playbook.triggers == BotPlaybookTriggers())
        #expect(playbook.priority == 50)
        #expect(playbook.staleAfterD == 14)
        #expect(playbook.verifiedAtMs == 0)
        #expect(!playbook.stale)
        #expect(playbook.enabled)
        #expect(playbook.version == 1)
        #expect(!playbook.isFleet)
        #expect(playbook.triggerSummary == "No triggers")
        let triggers = try decoder.decode(BotPlaybookTriggers.self, from: Data(#"{"regex":["ERR\\d{1,3}"]}"#.utf8))
        #expect(triggers == BotPlaybookTriggers(regex: [#"ERR\d{1,3}"#]))
    }

    @Test func decodesFullPlaybookAndEncodesExactKeys() throws {
        let json = Data("""
        {
            "slug":"s24","title":"S24 Document Signing","triggers":{"keywords":["Profil Zaufany"],"regex":["T[0-9]"],"error_codes":["E123"],"always":false},
            "priority":83,"body_md":"## Steps","verified_at_ms":1765000000000,"stale_after_d":28,
            "stale":true,"enabled":false,"version":3,"bot_id":"*","is_fleet":true
        }
        """.utf8)
        let playbook = try JSONDecoder().decode(BotPlaybook.self, from: json)
        #expect(playbook.id == "fleet:s24")
        #expect(playbook.title == "S24 Document Signing")
        #expect(playbook.botID == "*")
        #expect(playbook.triggers == BotPlaybookTriggers(keywords: ["Profil Zaufany"], regex: ["T[0-9]"], errorCodes: ["E123"]))
        #expect(playbook.triggerSummary == "Profil Zaufany, E123, /T[0-9]/")
        #expect(playbook.priority == 83 && playbook.staleAfterD == 28)
        #expect(playbook.bodyMd == "## Steps")
        #expect(playbook.verifiedAtMs == 1_765_000_000_000)
        #expect(playbook.stale && !playbook.enabled && playbook.version == 3)
        let expected = try #require(JSONSerialization.jsonObject(with: json) as? NSDictionary)
        let encoded = try JSONSerialization.jsonObject(with: JSONEncoder().encode(playbook)) as? NSDictionary
        #expect(encoded == expected)
    }

    @Test func generatesSlugsAndParsesTriggers() {
        #expect(BotPlaybookDraft.slugify("S24 Document Signing") == "s24-document-signing")
        #expect(BotPlaybookDraft.slugify("  Podpis / Zaufany — Żółć! ") == "podpis-zaufany-zolc")
        #expect(BotPlaybookDraft.slugify("🔐") == "")
        #expect(BotPlaybookDraft.slugify(String(repeating: "a", count: 63) + " b").count == 63)
        #expect(BotPlaybookTriggers.parseKeywords(" S24, Profil Zaufany\r\n\n Bank , ") == ["S24", "Profil Zaufany", "Bank"])
        #expect(BotPlaybookTriggers.parseRegex("  [0-9]{1,3}\n\n ^S24|Bank$ \r\n") == ["[0-9]{1,3}", "^S24|Bank$"])
    }

    @Test func labelsStatus() throws {
        for (enabled, stale, verified, label) in [
            (false, true, 0, "Disabled"),
            (true, true, 0, "Unverified"),
            (true, true, 1, "Stale"),
            (true, false, 1, "Verified")
        ] {
            let json = Self.minimum.dropLast() + """
            ,"enabled":\(enabled),"stale":\(stale),"verified_at_ms":\(verified)}
            """
            let playbook = try JSONDecoder().decode(BotPlaybook.self, from: Data(json.utf8))
            #expect(playbook.statusLabel == label)
            #expect(playbook.isUnverified == (verified == 0))
        }
    }

    @Test func clientRoundTripsPlaybookRoutes() async throws {
        let draft = BotPlaybookDraft(
            slug: "s24", title: "S24 Document Signing",
            triggers: .init(keywords: ["Profil Zaufany"], regex: ["[0-9]{1,3}"], errorCodes: ["E123"]),
            priority: 83, staleAfterD: 28, fleet: true
        )
        let base = "/api/bots/bot-1/playbooks"
        let mock = MockHTTPProtocol.serve { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer test")
            let row = ["slug": draft.slug, "title": draft.title, "body_md": draft.bodyMd, "bot_id": "*", "is_fleet": true] as [String: Any]
            if request.httpMethod == "GET" && request.url?.path == base {
                return (200, ["playbooks": [row]])
            }
            #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? NSDictionary
            switch (request.httpMethod, request.url?.path) {
            case ("POST", base):
                #expect(body == [
                    "slug": "s24", "title": "S24 Document Signing", "body_md": draft.bodyMd, "priority": 83,
                    "stale_after_d": 28, "fleet": true,
                    "triggers": ["keywords": ["Profil Zaufany"], "regex": ["[0-9]{1,3}"], "error_codes": ["E123"], "always": false]
                ] as NSDictionary)
                return (201, ["playbook": row.merging(["version": 2]) { _, new in new }])
            case ("POST", base + "/s24/verify"):
                #expect(body == ["fleet": true] as NSDictionary)
                return (200, ["playbook": row.merging(["verified_at_ms": 1_765_000_000_000 as Int64]) { _, new in new }])
            case ("PATCH", base + "/s24"):
                #expect(body == ["fleet": true, "enabled": false] as NSDictionary)
                return (200, ["playbook": row.merging(["enabled": false]) { _, new in new }])
            default:
                return (404, ["error": "Unexpected route"])
            }
        }
        var client = HerdrClient(baseURL: try #require(URL(string: "https://\(mock.host)")), token: "test")
        client.session = mock.session
        let listed = try await client.listPlaybooks(botID: "bot-1")
        #expect(listed.map(\.id) == ["fleet:s24"])
        let saved = try await client.upsertPlaybook(botID: "bot-1", draft: draft)
        #expect(saved.version == 2)
        let verified = try await client.verifyPlaybook(botID: "bot-1", slug: "s24", isFleet: true)
        #expect(verified.statusLabel == "Verified")
        let disabled = try await client.setPlaybookEnabled(botID: "bot-1", slug: "s24", enabled: false, isFleet: true)
        #expect(disabled.statusLabel == "Disabled")
        #expect(MockHTTPProtocol.recorded(mock.host).count == 4)
    }

    @Test func clientSurfacesOlderWorkspaceResponse() async throws {
        let mock = MockHTTPProtocol.serve { _ in (404, ["error": "no route"]) }
        var client = HerdrClient(baseURL: try #require(URL(string: "https://\(mock.host)")), token: "test")
        client.session = mock.session
        await #expect(throws: HerdrClient.Failure.http(404, "no route")) {
            try await client.listPlaybooks(botID: "bot-1")
        }
    }

    @Test func distinguishesMissingRoute404FromStructuredServer404() {
        let empty404 = HerdrClient.failure(status: 404, body: Data())
        let plainText404 = HerdrClient.failure(status: 404, body: Data("Not Found".utf8))
        let botUnknown404 = HerdrClient.failure(
            status: 404,
            body: Data(#"{"code":"bot_unknown","error":"No bot with this id is registered on this server."}"#.utf8)
        )
        let serverError500 = HerdrClient.failure(status: 500, body: Data())

        #expect(BotPlaybooksPanel.isUnavailableResponse(empty404))
        #expect(BotPlaybooksPanel.isUnavailableResponse(plainText404))
        #expect(!BotPlaybooksPanel.isUnavailableResponse(botUnknown404))
        #expect(!BotPlaybooksPanel.isUnavailableResponse(serverError500))
    }

    @Test func decodesAndEncodesAlwaysStandingRuleTriggers() throws {
        let legacyJSON = Data("""
        {"slug":"legacy","title":"Legacy","triggers":{"keywords":["bank"]},"body_md":"## Steps","bot_id":"bot-1"}
        """.utf8)
        let legacy = try JSONDecoder().decode(BotPlaybook.self, from: legacyJSON)
        #expect(!legacy.triggers.always)
        #expect(!legacy.isStandingRule)
        #expect(legacy.triggerSummary == "bank")

        let standingJSON = Data("""
        {"slug":"route-2fa","title":"2FA Routing","triggers":{"always":true},"body_md":"Use Vault key Work 2FA.","bot_id":"bot-1","stale":true,"verified_at_ms":0}
        """.utf8)
        let standing = try JSONDecoder().decode(BotPlaybook.self, from: standingJSON)
        #expect(standing.triggers.always)
        #expect(standing.isStandingRule)
        #expect(standing.triggerSummary == "Always included")
        #expect(standing.statusLabel == "Always on")
        let encoded = try JSONSerialization.jsonObject(with: JSONEncoder().encode(standing.triggers)) as? NSDictionary
        #expect(encoded?["always"] as? Bool == true)

        let stripped = HerdrPassedOn.strippingInjectedGuidance("""
        [Standing Rules — follow on every turn]
        ### 2FA Routing (route-2fa)
        Use Vault key Work 2FA.
        [/Standing Rules]

        Actual message body
        """)
        #expect(stripped == "Actual message body")
    }

    @Test func stripsMultiParagraphMatchedPlaybooksAndUnclosedStandingRules() throws {
        // Explicit [/Matched Playbook] envelope with multi-paragraph freeform body + Standing Rules
        let delimited = """
        [Standing Rules — follow on every turn]
        ### 2FA Routing (route-2fa)
        Check Vault first.

        Second paragraph of standing rule.
        [/Standing Rules]

        [Matched Playbook: custom-freeform | verified 2026-04-01]
        First freeform paragraph.

        Second freeform paragraph without headings.
        [/Matched Playbook]

        [Message from the bot Jarvis, passed on by SwarmHub] ask #42
        Please confirm the invoice total.
        """
        let passed = HerdrPassedOn(delimited)
        #expect(passed.body == "Please confirm the invoice total.")

        // Legacy unclosed multi-paragraph structured [Matched Playbook: ...] with blank lines between sections
        let legacyStructured = """
        [Standing Rules — follow on every turn]
        ### Login Rule (login-rule)
        Use Chrome Work profile.
        [/Standing Rules]

        [Matched Playbook: runstage-render-clip | verified 2026-04-01]
        [STALE PLAYBOOK — last verified 2026-04-01; verify paths/accounts before running]
        ## Canonical State
        - Account: runstage_prod.

        ## Preflight
        1. Confirm balance.

        ## Steps
        1. Run CLI runner.

        Extra step note.

        ## Known Error Recovery
        - Re-auth on 401.

        Render clip 9 now.
        """
        #expect(HerdrPassedOn.strippingInjectedGuidance(legacyStructured) == "Render clip 9 now.")

        // Standalone [Matched Playbook: ...] (single-paragraph, multi-paragraph legacy, and closed)
        #expect(HerdrPassedOn.strippingInjectedGuidance("""
        [Matched Playbook: solo | verified 2026-04-01]
        Use the CLI runner.
        """) == "")
        #expect(HerdrPassedOn.strippingInjectedGuidance("""
        [Matched Playbook: solo-multi | verified 2026-04-01]
        ## Canonical State
        - Account: prod

        ## Steps
        1. Run deploy
        """) == "")
        #expect(HerdrPassedOn.strippingInjectedGuidance("""
        [Matched Playbook: solo-closed | verified 2026-04-01]
        Paragraph 1.

        Paragraph 2.
        [/Matched Playbook]
        """) == "")

        // Unclosed [Standing Rules ...] must not leak trailing paragraphs
        #expect(HerdrPassedOn.strippingInjectedGuidance("""
        [Standing Rules — follow on every turn]
        ### Rule One (r1)
        Never leak rule one.

        ### Rule Two (r2)
        Never leak rule two.
        """) == "")

        // Unclosed [Standing Rules ...] followed by an unmistakable exchange header jumps to the exchange
        let unclosedBeforeExchange = """
        [Standing Rules — follow on every turn]
        ### Rule One (r1)
        Truncated rule without closing tag.

        [Message from the bot Jarvis, passed on by SwarmHub] tell #99
        Build is green.
        """
        #expect(HerdrPassedOn(unclosedBeforeExchange).body == "Build is green.")

        // BotExchangeInfo strips injected guidance from message.content
        let exchangeMessage = ChatMessage(
            role: .system,
            content: """
            [Standing Rules — follow on every turn]
            ### Rule One (r1)
            Check Vault.
            [/Standing Rules]

            [Matched Playbook: billing | verified 2026-04-01]
            ## Canonical State
            - Billing portal

            ## Steps
            1. Open invoices
            [/Matched Playbook]

            Please pay invoice #108.
            """,
            metadata: [
                "herdrExchangeFrom": "Jarvis",
                "herdrExchangeTo": "Operator",
                "herdrExchangeKind": "ask",
                "herdrExchangeID": "108",
            ]
        )
        let exchangeInfo = try #require(BotExchangeInfo(message: exchangeMessage))
        #expect(exchangeInfo.body == "Please pay invoice #108.")
    }
}
