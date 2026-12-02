import Foundation
import CoreFoundation

/// An offer in a closed reply fence. Only the person's click can change the server setting.
struct HerdrSleepRequest: Equatable, Sendable {
    static let op = "set_sleep", perReply = 4, botLimit = 12, reasonLimit = 240
    static let marker = "\"op\":\"set_sleep\""
    static let brief = """
        Offer sleep for idle/noisy peers or wake (false) when needed. The person clicks to apply.
        ```swarmhub
        {"op":"set_sleep","sleeping":true,"bots":["Research"],"reason":"No active tasks right now."}
        ```
        """

    let bots: [String]
    let sleeping: Bool
    let reason: String?

    static func requests(in reply: String) -> [Self] {
        Array(HerdrBotRequest.objects(in: reply).lazy.compactMap(Self.init).prefix(perReply))
    }

    init?(_ object: [String: Any]) {
        guard object["op"] as? String == Self.op else { return nil }
        var state: Bool?
        if let value = object["sleeping"] {
            guard let flag = value as? NSNumber, CFGetTypeID(flag) == CFBooleanGetTypeID() else { return nil }
            state = flag.boolValue
        }
        if let value = object["action"] {
            guard let action = value as? String, ["sleep", "wake"].contains(action),
                  state == nil || state == (action == "sleep") else { return nil }
            state = action == "sleep"
        }
        guard let state else { return nil }
        sleeping = state

        let names: [String]
        if let list = object["bots"] as? [String], object["bot"] == nil { names = list }
        else if let one = object["bot"] as? String, object["bots"] == nil { names = [one] }
        else { return nil }
        guard !names.isEmpty, names.count <= Self.botLimit else { return nil }
        var unique: [String] = []
        for raw in names {
            guard let name = HerdrBotRequest.name(raw) else { return nil }
            if !unique.contains(where: { $0.caseInsensitiveCompare(name) == .orderedSame }) { unique.append(name) }
        }
        bots = unique
        let why = (object["reason"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        reason = why.isEmpty ? nil : String(why.prefix(Self.reasonLimit))
    }

    var summary: String {
        let names = bots.joined(separator: ", ")
        return sleeping ? "Offered to put \(names) to sleep" : "Offered to wake \(names)"
    }
}
