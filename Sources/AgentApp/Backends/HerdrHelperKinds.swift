import Foundation

/// Which models the server tries for each kind of helper task, first choice first (`GET` and `POST
/// /api/helper-capabilities`). The server owns it, checks every save and refuses one made over an older revision.
/// The app changes the orders and the switches, and sends the other fields back as it read them.
struct HerdrHelperMatrix: Decodable, Sendable, Equatable {
    struct Near: Decodable, Sendable, Equatable { var week: Int; var fiveHour: Int; var paceFrom: Int }

    struct Model: Decodable, Sendable, Equatable {
        var template: String
        var model: String
        var weight: Int
        var enabled: Bool
        /// An account that may go away: the server skips it when it is missing, and no list may depend on it.
        var optional: Bool? = nil
        var effort: [String: String]? = nil
        var note: String? = nil

        var body: [String: Any] {
            var fields: [String: Any] = ["template": template, "model": model, "weight": weight, "enabled": enabled]
            fields["optional"] = optional
            fields["effort"] = effort
            fields["note"] = note
            return fields
        }
    }

    /// One entry of an order: a model by its short name, alone or with its quality tier (1 is the best). Models in
    /// one tier are equally good for the kind, and the server starts on the one that will use less of its quota.
    struct Candidate: Decodable, Sendable, Equatable, ExpressibleByStringLiteral {
        var model: String
        var tier: Int?

        private enum CodingKeys: String, CodingKey { case model, tier }

        init(model: String, tier: Int? = nil) { self.model = model; self.tier = tier }

        init(stringLiteral value: String) { self.init(model: value) }

        init(from decoder: any Decoder) throws {
            if let name = try? decoder.singleValueContainer().decode(String.self) {
                self.init(model: name)
            } else {
                let fields = try decoder.container(keyedBy: CodingKeys.self)
                self.init(model: try fields.decode(String.self, forKey: .model), tier: try fields.decodeIfPresent(Int.self, forKey: .tier))
            }
        }

        var body: Any {
            guard let tier else { return model }
            return ["model": model, "tier": tier] as [String: Any]
        }
    }

    struct Kind: Decodable, Sendable, Equatable {
        var difficulty: String
        var spendNearLimit: Bool? = nil
        var order: [Candidate]
        /// Orders of their own for easy and hard tasks; nil uses `order`.
        var easy: [Candidate]? = nil
        var hard: [Candidate]? = nil

        var body: [String: Any] {
            var fields: [String: Any] = ["difficulty": difficulty, "order": order.map { $0.body }]
            fields["spend_near_limit"] = spendNearLimit
            fields["easy"] = easy?.map { $0.body }
            fields["hard"] = hard?.map { $0.body }
            return fields
        }
    }

    struct Review: Decodable, Sendable, Equatable {
        var order: [String]
        var effort: [String: String]? = nil
        var allowSameProvider: Bool? = nil

        var body: [String: Any] {
            var fields: [String: Any] = ["order": order]
            fields["effort"] = effort
            fields["allow_same_provider"] = allowSameProvider
            return fields
        }
    }

    var v: Int
    /// The revision that was read. The server refuses a save over any other.
    var rev: Int
    /// Off: a trial. The difficulty picks the model, and the server only records what a kind would have picked.
    var enabled: Bool
    var near: Near
    /// By the short name that the orders use.
    var models: [String: Model]
    var kinds: [String: Kind]
    var review: Review

    /// The `POST` body, in the bridge's own field names.
    var body: [String: Any] {
        ["v": v, "rev": rev, "enabled": enabled,
         "near": ["week": near.week, "five_hour": near.fiveHour, "pace_from": near.paceFrom],
         "models": models.mapValues { $0.body }, "kinds": kinds.mapValues { $0.body }, "review": review.body]
    }
}

/// What `GET /api/helper-capabilities` answers (a `POST` that saved answers the same). Everything beside the matrix
/// may be missing.
struct HerdrHelperKindSettings: Decodable, Sendable, Equatable {
    /// What a kind starts on now, or why it cannot start.
    struct Pick: Decodable, Sendable, Equatable {
        var model: String? = nil
        var rank: Int? = nil
        var reason: String? = nil
        var problem: String? = nil
    }

    /// The quota that a model spends.
    struct Pool: Decodable, Sendable, Equatable {
        var level: String? = nil
        var unknown: Bool? = nil
        var week: Int? = nil
        var fiveHour: Int? = nil
        var resetsMs: Int64? = nil
        /// The use in percent that its most strained period ends with at the pace so far; above 100 it runs out early.
        var projectedPct: Double? = nil

        var summary: String {
            if level == "out" {
                guard let resetsMs else { return "No quota left" }
                let reset = Date(timeIntervalSince1970: Double(resetsMs) / 1_000)
                return "No quota left until \(reset.formatted(date: .abbreviated, time: .shortened))"
            }
            var used = [week.map { "\($0)% of the week used" }, fiveHour.map { "\($0)% of 5 hours used" }].compactMap { $0 }.joined(separator: ", ")
            if unknown == true || used.isEmpty { return "No recent quota reading" }
            if let projectedPct { used += ", on course for \(Int(projectedPct.rounded()))% by the reset" }
            return level == "near" ? "Near its limit: \(used)" : used
        }
    }

    struct Now: Decodable, Sendable, Equatable { var picks: [String: Pick]? = nil; var pools: [String: Pool?]? = nil }

    var matrix: HerdrHelperMatrix
    /// Why the saved matrix cannot be used; the server then shows its built-in one.
    var problem: String? = nil
    var now: Now? = nil

    func pool(of model: String) -> Pool? { now?.pools?[model] ?? nil }
}

extension HerdrHelperMatrix {
    /// One list that a person puts in order: a kind's own, or the one it uses for easy or for hard tasks.
    struct List: Hashable, Identifiable, Sendable {
        enum Level: String, Sendable { case easy, hard }
        let kind: String
        var level: Level? = nil

        var id: String { kind + "/" + (level?.rawValue ?? "") }
        var title: String {
            let name = HerdrHelperMatrix.kindTitles.first { $0.id == kind }?.title ?? kind
            return level.map { "\(name): \($0.rawValue) tasks" } ?? name
        }
    }

    static let kindTitles: [(id: String, title: String)] = [
        ("vision_video_3d", "Images, video and 3D"), ("coding", "Coding"), ("architecture_review", "Architecture and audits"),
        ("research_long_ctx", "Research"), ("ops_quick", "Quick operations"), ("writing_pl", "Writing in Polish"),
    ]

    /// The known kinds in a fixed order, then any that a newer server added.
    var lists: [List] {
        let known = Self.kindTitles.map(\.id)
        return (known.filter { kinds[$0] != nil } + kinds.keys.filter { !known.contains($0) }.sorted()).flatMap { kind in
            [List(kind: kind)] + (kinds[kind]?.easy == nil ? [] : [List(kind: kind, level: .easy)])
                + (kinds[kind]?.hard == nil ? [] : [List(kind: kind, level: .hard)])
        }
    }

    /// Whether the kind's own difficulty is decided by this list: by its easy or hard list if there is one for that
    /// difficulty, else by the general one.
    func usesOwnDifficulty(_ list: List) -> Bool {
        guard let kind = kinds[list.kind] else { return false }
        let own: List.Level? = switch List.Level(rawValue: kind.difficulty) {
        case .easy where kind.easy != nil: .easy
        case .hard where kind.hard != nil: .hard
        default: nil
        }
        return list.level == own
    }

    subscript(list: List) -> [Candidate] {
        get {
            switch list.level {
            case nil: kinds[list.kind]?.order ?? []
            case .easy: kinds[list.kind]?.easy ?? []
            case .hard: kinds[list.kind]?.hard ?? []
            }
        }
        set {
            switch list.level {
            case nil: kinds[list.kind]?.order = newValue
            case .easy: kinds[list.kind]?.easy = newValue
            case .hard: kinds[list.kind]?.hard = newValue
            }
        }
    }

    /// Moves a model one place up (-1) or down (1); at the end of the list nothing changes. A quality tier belongs to
    /// the place and not to the model, because the server takes a list only with its best tier first.
    mutating func move(at index: Int, by step: Int, in list: List) {
        var order = self[list]
        guard order.indices.contains(index), order.indices.contains(index + step) else { return }
        let moved = order[index].model
        order[index].model = order[index + step].model
        order[index + step].model = moved
        self[list] = order
    }

    /// The quality tier of each entry, as the server reads it: an entry without one is a tier below the one before it.
    func tiers(of list: List) -> [Int] {
        var last = 0
        return self[list].map { entry -> Int in
            last = entry.tier ?? last + 1
            return last
        }
    }

    /// Whether the list has another model of the same quality.
    func hasEqual(at index: Int, in list: List) -> Bool {
        let all = tiers(of: list)
        return all.indices.contains(index) && all.filter { $0 == all[index] }.count > 1
    }

    /// Models by name, for the switches and for adding one to a list.
    var modelNames: [String] { models.keys.sorted() }

    /// What a person reads for a model. Two accounts can offer the same one; then the short name tells them apart.
    func title(of model: String) -> String {
        guard let row = models[model], let label = HerdrModelNames.label(row.model), !label.isEmpty else { return model }
        return models.values.filter { $0.model == row.model }.count > 1 ? "\(label) (\(model))" : label
    }

    /// The server refuses a list in which every model is off or optional.
    var problem: String? {
        lists.first { list in !self[list].contains { models[$0.model]?.enabled == true && models[$0.model]?.optional != true } }.map { "Turn on at least one model for \($0.title)." }
    }
}

extension HerdrClient {
    /// nil from an older workspace, which has no kinds of tasks.
    func helperKinds() async throws -> HerdrHelperKindSettings? {
        do {
            let settings: HerdrHelperKindSettings = try await get("/api/helper-capabilities")
            return settings
        } catch HerdrClient.Failure.http(404, _) {
            return nil
        }
    }

    /// Saves over the revision that was read. The server answers 409 when someone else saved first.
    func saveHelperKinds(_ matrix: HerdrHelperMatrix) async throws -> HerdrHelperKindSettings {
        try await post("/api/helper-capabilities", matrix.body)
    }
}
