import Foundation

/// Shared pure-Swift JSON wire utilities and URL/address helpers for SwarmHub (macOS + iOS).
public enum SwarmHubWire {
    /// Canonical JSON decoder using default keys (matching HerdrWorkspace snake_case JSON).
    /// All shared `SwarmHubCore` models also accept camelCase keys produced by
    /// `JSONDecoder.KeyDecodingStrategy.convertFromSnakeCase`.
    public static func makeDecoder() -> JSONDecoder {
        JSONDecoder()
    }

    /// JSON decoder configured with `.convertFromSnakeCase` (matching iOS `WorkspaceAPI.decoder`).
    public static func makeSnakeCaseDecoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }

    /// Canonical JSON encoder emitting exact snake_case wire keys expected by HerdrWorkspace.
    public static func makeEncoder() -> JSONEncoder {
        JSONEncoder()
    }

    /// Parses `https://host:port` from user input; allows plain `http` only for loopback addresses.
    public static func address(_ typed: String) -> URL? {
        var text = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        while text.hasSuffix("/") { text.removeLast() }
        if !text.contains("://") { text = "https://" + text }
        guard let url = URL(string: text),
              let scheme = url.scheme?.lowercased(),
              let host = url.host,
              !host.isEmpty,
              url.path.isEmpty || url.path == "/",
              url.query == nil
        else { return nil }
        if scheme == "https" { return url }
        if scheme == "http", ["127.0.0.1", "localhost"].contains(host.lowercased()) { return url }
        return nil
    }

    /// Percent-encodes a single URL path segment (including escaping `/`).
    public static func pathSegment(_ text: String) -> String {
        text.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))) ?? text
    }

    /// Percent-encodes a single URL query parameter value.
    public static func queryValue(_ text: String) -> String {
        text.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed.subtracting(CharacterSet(charactersIn: "&=+#?"))) ?? text
    }
}

/// Dynamic coding key supporting dual snake_case + camelCase decoding so shared `SwarmHubCore`
/// models decode identically under both default `JSONDecoder` (macOS) and `.convertFromSnakeCase` (iOS).
internal struct WireKey: CodingKey, Hashable {
    var stringValue: String
    var intValue: Int? { nil }

    init(stringValue: String) {
        self.stringValue = stringValue
    }

    init?(intValue: Int) {
        nil
    }

    init(_ name: String) {
        self.stringValue = name
    }

    /// Converts a snake_case key (e.g. `"bot_id"`) to the exact camelCase form emitted by
    /// Foundation's `JSONDecoder.KeyDecodingStrategy.convertFromSnakeCase` (e.g. `"botId"`).
    static func camelCase(for snake: String) -> String? {
        guard snake.contains("_") else { return nil }
        let parts = snake.split(separator: "_", omittingEmptySubsequences: false)
        guard parts.count > 1 else { return nil }
        var result = String(parts[0])
        for part in parts.dropFirst() {
            if let first = part.first {
                result.append(first.uppercased())
                result.append(contentsOf: part.dropFirst())
            }
        }
        return result == snake ? nil : result
    }
}

internal extension KeyedDecodingContainer where Key == WireKey {
    func decodeWire<T: Decodable>(_ type: T.Type, _ snake: String, camel: String? = nil) throws -> T {
        let primary = WireKey(snake)
        if contains(primary) {
            return try decode(type, forKey: primary)
        }
        if let alt = camel ?? WireKey.camelCase(for: snake) {
            let secondary = WireKey(alt)
            if contains(secondary) {
                return try decode(type, forKey: secondary)
            }
        }
        return try decode(type, forKey: primary)
    }

    func decodeWireIfPresent<T: Decodable>(_ type: T.Type, _ snake: String, camel: String? = nil) throws -> T? {
        let primary = WireKey(snake)
        if contains(primary) {
            return try decodeIfPresent(type, forKey: primary)
        }
        if let alt = camel ?? WireKey.camelCase(for: snake) {
            let secondary = WireKey(alt)
            if contains(secondary) {
                return try decodeIfPresent(type, forKey: secondary)
            }
        }
        return nil
    }
}
