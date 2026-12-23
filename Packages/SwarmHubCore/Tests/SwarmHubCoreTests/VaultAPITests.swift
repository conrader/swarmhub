import Foundation
import Testing
@testable import SwarmHubCore

private final class VaultMockTransport: SwarmHubHTTPTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var _endpoints: [SwarmHubEndpoint] = []
    private let handler: @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse

    var endpoints: [SwarmHubEndpoint] { lock.withLock { _endpoints } }

    init(handler: @escaping @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse) {
        self.handler = handler
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        lock.withLock { _endpoints.append(endpoint) }
        return try await handler(endpoint)
    }
}

private func decodeJSON(_ data: Data?) throws -> [String: Any] {
    let raw = try #require(data)
    return try #require(JSONSerialization.jsonObject(with: raw) as? [String: Any])
}

struct VaultAPITests {
    private let validEntryID = "0123456789abcdef0123456789abcdef"
    private let validRequestID = "abcdef0123456789abcdef0123456789"
    private let validGrantID = "fedcba9876543210fedcba9876543210"

    @Test func validatesHexIDsNamesValuesAndRedactsDescriptions() throws {
        #expect(VaultValidation.isValidHexID(validEntryID))
        #expect(!VaultValidation.isValidHexID("short"))
        #expect(!VaultValidation.isValidHexID("0123456789ABCDEF0123456789ABCDEF")) // uppercase rejected
        #expect(!VaultValidation.isValidHexID("../etc/passwd0123456789abcdef012"))

        #expect(VaultValidation.isValidName("OPENAI_API_KEY"))
        #expect(VaultValidation.isValidName("My Key 1.2-beta_3"))
        #expect(!VaultValidation.isValidName(""))
        #expect(!VaultValidation.isValidName(" LEADING"))
        #expect(!VaultValidation.isValidName("TRAILING "))
        #expect(!VaultValidation.isValidName("LINE\n"))
        #expect(!VaultValidation.isValidName("bad/name"))
        #expect(!VaultValidation.isValidName(String(repeating: "a", count: 81)))

        #expect(VaultValidation.isValidValue("s3cr3t-value!"))
        #expect(!VaultValidation.isValidValue(""))
        #expect(!VaultValidation.isValidValue("line1\nline2"))
        #expect(!VaultValidation.isValidValue(String(repeating: "x", count: 4097)))

        // Security: secret values must never leak into string/debug descriptions.
        let secret = "super-sensitive-credential-999"
        #expect(!String(describing: VaultDecision.save(secret)).contains(secret))
        #expect(!String(describing: VaultDecision.allowRepeated(secret)).contains(secret))
        #expect(!String(describing: VaultDecision.allowPermanently(secret)).contains(secret))
        #expect(!String(describing: VaultDecisionPayload(.save(secret))).contains(secret))
        #expect(!String(describing: VaultCreateRequest(name: "KEY", value: secret)).contains(secret))
        #expect(!String(describing: VaultReplaceRequest(value: secret, revision: 1)).contains(secret))
        #expect(!String(describing: VaultSecretRevealResponse(name: "KEY", value: secret)).contains(secret))
        #expect(!String(reflecting: VaultSecretRevealResponse(name: "KEY", value: secret)).contains(secret))

        #expect(throws: SwarmHubEndpointError.invalidPathComponent("bad-id")) {
            _ = try SwarmHubEndpoint.vaultRename(id: "bad-id", revision: 1, name: "NEW")
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("bad-id")) {
            _ = try SwarmHubEndpoint.vaultDecide(id: "bad-id", decision: .cancel)
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("bad-id")) {
            _ = try SwarmHubEndpoint.vaultRevokeGrant(id: "bad-id")
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("bad/name")) {
            _ = try SwarmHubEndpoint.vaultRevealSecret(name: "bad/name")
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent(" LEADING")) {
            _ = try SwarmHubEndpoint.vaultRevealSecret(name: " LEADING")
        }
    }

    @Test func decodesVaultListingAndRequestsWithBothDecoders() throws {
        let listingJSON = Data("""
        {
          "configured": true,
          "entries": [
            {"id":"\(validEntryID)","name":"STRIPE_KEY","revision":3,"updated_ms":1700000001000}
          ],
          "bindings": [
            {"name":"STRIPE_KEY","used_by":["Google Drive","Slack events"],"present":true}
          ],
          "grants": [
            {"id":"\(validGrantID)","bot":"Research","name":"STRIPE_KEY"}
          ]
        }
        """.utf8)

        let requestsJSON = Data("""
        [
          {
            "id":"\(validRequestID)",
            "bot":"Research",
            "name":"REVOLUT_PIN",
            "label":"Revolut",
            "description":"Check account balance",
            "needs_value":true,
            "proposal":false,
            "can_allow_permanently":true
          },
          {
            "id":"\(validEntryID)",
            "bot":"Ops",
            "name":"GITHUB_TOKEN",
            "label":"GitHub",
            "description":"Save token from chat",
            "needs_value":false,
            "proposal":true,
            "can_allow_permanently":false
          }
        ]
        """.utf8)

        for decoder in [SwarmHubWire.makeDecoder(), SwarmHubWire.makeSnakeCaseDecoder()] {
            let listing = try decoder.decode(VaultListing.self, from: listingJSON)
            #expect(listing.configured)
            #expect(listing.entries == [VaultEntry(id: validEntryID, name: "STRIPE_KEY", revision: 3, updatedMs: 1700000001000)])
            #expect(listing.bindings == [VaultBinding(name: "STRIPE_KEY", usedBy: ["Google Drive", "Slack events"], present: true)])
            #expect(listing.grants == [VaultGrant(id: validGrantID, bot: "Research", name: "STRIPE_KEY")])

            let requests = try decoder.decode([VaultRequest].self, from: requestsJSON)
            #expect(requests.count == 2)
            #expect(requests[0].needsValue)
            #expect(!requests[0].isProposal)
            #expect(requests[0].canAllowPermanently)
            #expect(requests[0].accessOptions == [.once, .repeated, .permanent])

            #expect(requests[1].isProposal)
            #expect(!requests[1].needsValue)
            #expect(requests[1].accessOptions.isEmpty)
        }
    }

    @Test func encodesAllDecisionPayloadsMatchingRustDenyUnknownFields() throws {
        let saveWithVal = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .save("abc")).body)
        #expect(Set(saveWithVal.keys) == Set(["action", "value"]))
        #expect(saveWithVal["action"] as? String == "save")
        #expect(saveWithVal["value"] as? String == "abc")

        let saveNoVal = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .save(nil)).body)
        #expect(Set(saveNoVal.keys) == Set(["action"]))
        #expect(saveNoVal["action"] as? String == "save")

        let repeated = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .allowRepeated("xyz")).body)
        #expect(Set(repeated.keys) == Set(["action", "value"]))
        #expect(repeated["action"] as? String == "allow_repeated")
        #expect(repeated["value"] as? String == "xyz")

        let permanent = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .allowPermanently(nil)).body)
        #expect(Set(permanent.keys) == Set(["action"]))
        #expect(permanent["action"] as? String == "allow_permanently")

        let proposal = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .acceptProposal).body)
        #expect(Set(proposal.keys) == Set(["action"]))
        #expect(proposal["action"] as? String == "accept_proposal")

        let cancel = try decodeJSON(try SwarmHubEndpoint.vaultDecide(id: validRequestID, decision: .cancel).body)
        #expect(Set(cancel.keys) == Set(["action"]))
        #expect(cancel["action"] as? String == "cancel")
    }

    @Test func apiClientRoundTripsAllNineVaultRoutes() async throws {
        let entryID = validEntryID
        let reqID = validRequestID
        let grantID = validGrantID
        let transport = VaultMockTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/vault"):
                return SwarmHubHTTPResponse(data: Data(#"{"configured":true,"entries":[{"id":"\#(entryID)","name":"A","revision":1,"updated_ms":10}],"bindings":[],"grants":[{"id":"\#(grantID)","bot":"Bot","name":"A"}]}"#.utf8))
            case (.post, "/api/vault"):
                return SwarmHubHTTPResponse(data: Data(#"{"id":"\#(entryID)","name":"A","revision":1,"updated_ms":10}"#.utf8), statusCode: 201)
            case (.post, "/api/vault/\(entryID)/replace"):
                return SwarmHubHTTPResponse(data: Data(#"{"id":"\#(entryID)","name":"A","revision":2,"updated_ms":20}"#.utf8))
            case (.post, "/api/vault/\(entryID)/rename"):
                return SwarmHubHTTPResponse(data: Data(#"{"id":"\#(entryID)","name":"B","revision":3,"updated_ms":30}"#.utf8))
            case (.post, "/api/vault/\(entryID)/remove"):
                return SwarmHubHTTPResponse(data: Data(#"{"removed":true}"#.utf8))
            case (.get, "/api/vault/requests"):
                return SwarmHubHTTPResponse(data: Data(#"[{"id":"\#(reqID)","bot":"Bot","name":"B","label":"L","description":"D","needs_value":false,"proposal":false,"can_allow_permanently":true}]"#.utf8))
            case (.post, "/api/vault/requests/\(reqID)"):
                return SwarmHubHTTPResponse(data: Data(#"{"status":"resolved","name":"B"}"#.utf8))
            case (.post, "/api/vault/grants/\(grantID)/revoke"):
                // HerdrWorkspace returns a JSON boolean `true`.
                return SwarmHubHTTPResponse(data: Data("true".utf8))
            case (.post, "/api/vault/recover-session"):
                return SwarmHubHTTPResponse(data: Data(#"{"ended":true}"#.utf8))
            default:
                Issue.record("Unexpected Vault route: \(endpoint.method.rawValue) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }

        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)
        let listing = try await client.vaultListing()
        #expect(listing.entries.count == 1)
        #expect(listing.grants.count == 1)

        let created = try await client.vaultCreate(name: "A", value: "v1")
        #expect(created.revision == 1)

        let replaced = try await client.vaultReplace(id: entryID, revision: 1, value: "v2")
        #expect(replaced.revision == 2)

        let renamed = try await client.vaultRename(id: entryID, revision: 2, name: "B")
        #expect(renamed.name == "B")

        let removed = try await client.vaultRemove(id: entryID, revision: 3)
        #expect(removed.removed)

        let pending = try await client.vaultRequests()
        #expect(pending.count == 1)

        let decided = try await client.vaultDecide(id: reqID, decision: .allowRepeated(nil))
        #expect(decided.status == "resolved" && decided.name == "B")

        try await client.vaultRevokeGrant(id: grantID)

        let recovered = try await client.vaultRecoverSession(core: "core-1", botID: "BOT-UUID", address: "t1", createdMs: 42)
        #expect(recovered.ended)

        let calls = transport.endpoints
        #expect(calls.count == 9)
        let replaceBody = try decodeJSON(calls[2].body)
        #expect(replaceBody["value"] as? String == "v2" && replaceBody["revision"] as? Int == 1)
        let renameBody = try decodeJSON(calls[3].body)
        #expect(renameBody["name"] as? String == "B" && renameBody["revision"] as? Int == 2)
        let removeBody = try decodeJSON(calls[4].body)
        #expect(removeBody["revision"] as? Int == 3)
        let recoverBody = try decodeJSON(calls[8].body)
        #expect(recoverBody["core"] as? String == "core-1")
        #expect(recoverBody["bot"] as? String == "bot-uuid")
        let target = try #require(recoverBody["target"] as? [String: Any])
        #expect(target["address"] as? String == "t1" && target["created_ms"] as? Int == 42)
    }

    @Test func revealVaultSecretEncodesNameDecodesResponseAndRoundTrips() async throws {
        let revealJSON = Data(#"{"name":"My API Key","value":"synthetic-reveal-99"}"#.utf8)
        for decoder in [SwarmHubWire.makeDecoder(), SwarmHubWire.makeSnakeCaseDecoder()] {
            let decoded = try decoder.decode(VaultSecretRevealResponse.self, from: revealJSON)
            #expect(decoded == VaultSecretRevealResponse(name: "My API Key", value: "synthetic-reveal-99"))
        }

        let transport = VaultMockTransport { endpoint in
            #expect(endpoint.method == .post)
            #expect(endpoint.path == "/api/vault/secrets/My%20API%20Key/reveal")
            return SwarmHubHTTPResponse(data: revealJSON)
        }

        let client = SwarmHubAPIClient(transport: transport, convertFromSnakeCase: true)
        let revealed = try await client.revealVaultSecret(name: "My API Key")
        #expect(revealed.name == "My API Key")
        #expect(revealed.value == "synthetic-reveal-99")
        #expect(transport.endpoints.count == 1)
    }
}
