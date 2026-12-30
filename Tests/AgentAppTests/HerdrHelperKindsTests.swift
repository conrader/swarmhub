import Foundation
import Testing
@testable import AgentApp

// Settings → Helpers, "By kind of task": the server's order of models per kind (`/api/helper-capabilities`).

private let matrixJSON = """
{"v":1,"rev":4,"enabled":false,"near":{"week":85,"five_hour":90,"pace_from":50},
 "models":{
  "opus":{"template":"swarmhub-claude","model":"opus","weight":10,"enabled":true,"effort":{"easy":"medium","hard":"xhigh"}},
  "neon-high":{"template":"swarmhub-antigravity","model":"gemini-4-neon-high","weight":4,"enabled":true},
  "astra":{"template":"swarmhub-codex","model":"gpt-6.3-astra","weight":10,"enabled":false,"note":"No flat-rate plan"}},
 "kinds":{
  "vision_video_3d":{"difficulty":"hard","spend_near_limit":true,"order":["opus","astra","neon-high"]},
  "coding":{"difficulty":"medium","order":["opus","neon-high"],"easy":["neon-high","opus"]},
  "later_kind":{"difficulty":"easy","order":["opus"]}},
 "review":{"order":["neon-high","opus"],"effort":{"opus":"medium"},"allow_same_provider":false},
 "owner_enabled":["neon-high","opus"]}
"""

private let settingsJSON = """
{"matrix":\(matrixJSON),"problem":null,"past":[],
 "now":{"picks":{"vision_video_3d":{"model":"opus","rank":1,"reason":"1st choice"},"coding":{"problem":"No flat-rate model for coding has quota left."}},
        "pools":{"opus":{"pool":"Claude","level":"near","unknown":false,"week":86,"five_hour":12,"resets_ms":null},
                 "neon-high":{"pool":"Antigravity Gemini","level":"ok","unknown":true,"week":null,"five_hour":null,"resets_ms":null},"astra":null}}}
"""

private func decoded<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: Data(json.utf8))
}

private func sentBody(_ request: URLRequest) -> [String: Any] {
    var data = request.httpBody ?? Data()
    if data.isEmpty, let stream = request.httpBodyStream {
        stream.open()
        defer { stream.close() }
        var buffer = [UInt8](repeating: 0, count: 4_096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count > 0 else { break }
            data.append(buffer, count: count)
        }
    }
    return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
}

@Test func helperKindsKeepTheServersNamesAndSendEveryFieldBack() throws {
    let matrix = try decoded(HerdrHelperMatrix.self, matrixJSON)
    #expect(matrix.kinds["vision_video_3d"]?.spendNearLimit == true && matrix.models["neon-high"]?.effort == nil, "keys that name a kind or a model stay as the server wrote them")
    var original = try #require(JSONSerialization.jsonObject(with: Data(matrixJSON.utf8)) as? [String: Any])
    original["owner_enabled"] = nil // The server keeps this one itself.
    #expect(NSDictionary(dictionary: matrix.body) == NSDictionary(dictionary: original), "an unchanged matrix goes back as it came")
}

@Test func helperKindsDecodeWithoutTheOptionalParts() throws {
    let bare = try decoded(HerdrHelperKindSettings.self, """
    {"matrix":{"v":1,"rev":1,"enabled":true,"near":{"week":85,"five_hour":90,"pace_from":50},
      "models":{"opus":{"template":"a","model":"opus","weight":1,"enabled":true}},
      "kinds":{"coding":{"difficulty":"medium","order":["opus"]}},"review":{"order":["opus"]}},"some_later_field":7}
    """)
    #expect(bare.problem == nil && bare.now == nil && bare.pool(of: "opus") == nil && bare.matrix.review.allowSameProvider == nil)
    let review = try #require(bare.matrix.body["review"] as? [String: Any])
    #expect(review.count == 1, "a field that the server left out is not sent")
}

@Test func helperKindListsAreReorderedAndNeedOneModelThatIsOn() throws {
    var matrix = try decoded(HerdrHelperMatrix.self, matrixJSON)
    #expect(matrix.lists.map(\.title) == ["Images, video and 3D", "Coding", "Coding: easy tasks", "later_kind"], "known kinds first, then one from a newer server")
    let coding = HerdrHelperMatrix.List(kind: "coding"), easy = HerdrHelperMatrix.List(kind: "coding", level: .easy)
    matrix.move(at: 1, by: -1, in: coding)
    #expect(matrix[coding] == ["neon-high", "opus"] && matrix[easy] == ["neon-high", "opus"])
    matrix.move(at: 0, by: 1, in: easy)
    #expect(matrix[easy] == ["opus", "neon-high"] && matrix[coding] == ["neon-high", "opus"], "each list has its own order")
    let before = matrix
    matrix.move(at: 0, by: -1, in: coding); matrix.move(at: 1, by: 1, in: coding); matrix.move(at: 9, by: 1, in: coding)
    #expect(matrix == before, "nothing moves past either end")
    #expect(matrix.problem == nil)
    matrix.models["opus"]?.enabled = false
    #expect(matrix.problem == "Turn on at least one model for later_kind.")
}

@Test func helperKindTiersComeBackAsTheyWereReadAndStayBestFirst() throws {
    let tiered = matrixJSON.replacingOccurrences(
        of: #""order":["opus","neon-high"],"easy""#,
        with: #""order":[{"model":"opus","tier":1},{"model":"neon-high","tier":1},"astra"],"easy""#)
    var matrix = try decoded(HerdrHelperMatrix.self, tiered)
    let coding = HerdrHelperMatrix.List(kind: "coding"), video = HerdrHelperMatrix.List(kind: "vision_video_3d")
    #expect(matrix.tiers(of: coding) == [1, 1, 2] && matrix.tiers(of: video) == [1, 2, 3], "names alone are a strict order")
    let equal = [0, 1, 2, 3].map { matrix.hasEqual(at: $0, in: coding) }, alone = matrix.hasEqual(at: 0, in: video)
    #expect(equal == [true, true, false, false] && !alone)
    var original = try #require(JSONSerialization.jsonObject(with: Data(tiered.utf8)) as? [String: Any])
    original["owner_enabled"] = nil
    #expect(NSDictionary(dictionary: matrix.body) == NSDictionary(dictionary: original), "an unchanged matrix goes back as it came")
    matrix.move(at: 2, by: -1, in: coding)
    #expect(matrix[coding].map(\.model) == ["opus", "astra", "neon-high"] && matrix.tiers(of: coding) == [1, 1, 2], "the tier belongs to the place")
}

@Test func helperKindsKeepAnOptionalAccountAndNoListDependsOnIt() throws {
    let json = matrixJSON.replacingOccurrences(of: #""note":"No flat-rate plan"}},"#, with: #"""
        "note":"No flat-rate plan"},
          "neon-high-extra":{"template":"swarmhub-agy-123456abcdef","model":"gemini-4-neon-high","weight":4,"enabled":true,"optional":true}},
        """#)
    var matrix = try decoded(HerdrHelperMatrix.self, json)
    #expect(matrix.models["neon-high-extra"]?.optional == true && matrix.models["opus"]?.optional == nil)
    var original = try #require(JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
    original["owner_enabled"] = nil
    #expect(NSDictionary(dictionary: matrix.body) == NSDictionary(dictionary: original), "the server gets the field back")
    #expect(matrix.title(of: "neon-high-extra") != matrix.title(of: "neon-high") && matrix.title(of: "neon-high-extra").contains("neon-high-extra"), "the same model of two accounts")
    matrix[.init(kind: "later_kind")] = ["neon-high-extra"]
    #expect(matrix.problem == "Turn on at least one model for later_kind.")
}

@Test func helperKindsSayWhatStartsOnTheOneListTheKindsOwnDifficultyUses() throws {
    var matrix = try decoded(HerdrHelperMatrix.self, matrixJSON)
    let coding = HerdrHelperMatrix.List(kind: "coding"), easy = HerdrHelperMatrix.List(kind: "coding", level: .easy)
    func using() -> [HerdrHelperMatrix.List] { matrix.lists.filter { $0.kind == "coding" && matrix.usesOwnDifficulty($0) } }
    #expect(using() == [coding], "medium has no list of its own")
    matrix.kinds["coding"]?.difficulty = "easy"
    #expect(using() == [easy], "the general list does not decide while easy tasks have their own")
    matrix.kinds["coding"]?.difficulty = "hard"
    #expect(using() == [coding], "without a list for hard tasks the general one decides")
    matrix.kinds["coding"]?.hard = ["opus"]
    #expect(using() == [.init(kind: "coding", level: .hard)])
    #expect(!matrix.usesOwnDifficulty(.init(kind: "missing")))
}

@Test func helperKindsShowEachModelsQuota() throws {
    let settings = try decoded(HerdrHelperKindSettings.self, settingsJSON)
    #expect(settings.pool(of: "opus")?.summary == "Near its limit: 86% of the week used, 12% of 5 hours used")
    #expect(settings.pool(of: "neon-high")?.summary == "No recent quota reading" && settings.pool(of: "astra") == nil)
    #expect(HerdrHelperKindSettings.Pool(level: "ok", week: 40).summary == "40% of the week used")
    let projected = try decoded(HerdrHelperKindSettings.Pool.self, #"{"level":"ok","week":40,"five_hour":5,"projected_pct":56.4}"#)
    #expect(projected.summary == "40% of the week used, 5% of 5 hours used, on course for 56% by the reset")
    #expect(HerdrHelperKindSettings.Pool(level: "out", week: 100, resetsMs: 1_800_000_000_000).summary.hasPrefix("No quota left until "))
    #expect(settings.now?.picks?["coding"]?.problem != nil && settings.now?.picks?["vision_video_3d"]?.model == "opus")
}

@Test func helperKindsAreSavedOverTheRevisionThatWasReadAndAnOlderServerHasNone() async throws {
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/helper-capabilities" else { return (404, [:]) }
        let read = (try? JSONSerialization.jsonObject(with: Data(settingsJSON.utf8))) as? [String: Any] ?? [:]
        guard request.httpMethod == "POST" else { return (200, read) }
        var body = sentBody(request)
        guard body["rev"] as? Int == 4 else { return (409, ["error": "Someone saved it after you opened it. Load it again."]) }
        body["rev"] = 5
        return (200, ["matrix": body, "problem": NSNull()] as [String: Any])
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    var matrix = try #require(try await client.helperKinds()).matrix
    matrix.enabled = true
    matrix.move(at: 0, by: 1, in: .init(kind: "coding"))
    let saved = try await client.saveHelperKinds(matrix)
    #expect(saved.matrix.rev == 5 && saved.matrix.enabled && saved.matrix.kinds["coding"]?.order == ["neon-high", "opus"])
    matrix.rev = 3
    let behind = matrix
    await #expect(throws: HerdrClient.Failure.http(409, "Someone saved it after you opened it. Load it again.")) { try await client.saveHelperKinds(behind) }

    let (oldHost, oldSession) = MockHTTPProtocol.serve { _ in (404, [:]) }
    let older = HerdrClient(baseURL: try #require(URL(string: "http://\(oldHost)")), token: "test", session: oldSession)
    #expect(try await older.helperKinds() == nil, "an older workspace has no kinds, which is not a failure")
}
