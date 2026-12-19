import Foundation

/// Deterministic CTAP2 canonical CBOR value (RFC 7049 §3.9 / CTAP 2.2 §6).
enum CableCBORValue: Equatable, Sendable {
    case unsigned(UInt64)
    case negative(Int64) // negative values only (< 0)
    case bytes(Data)
    case text(String)
    case array([CableCBORValue])
    case map([(CableCBORValue, CableCBORValue)])
    case bool(Bool)
    case null

    static func int(_ value: Int) -> CableCBORValue {
        value >= 0 ? .unsigned(UInt64(value)) : .negative(Int64(value))
    }

    static func int64(_ value: Int64) -> CableCBORValue {
        value >= 0 ? .unsigned(UInt64(value)) : .negative(value)
    }

    var mapEntries: [(CableCBORValue, CableCBORValue)]? {
        if case .map(let entries) = self { return entries }
        return nil
    }

    var arrayValue: [CableCBORValue]? {
        if case .array(let items) = self { return items }
        return nil
    }

    var bytesValue: Data? {
        if case .bytes(let data) = self { return data }
        return nil
    }

    var textValue: String? {
        if case .text(let string) = self { return string }
        return nil
    }

    var boolValue: Bool? {
        if case .bool(let flag) = self { return flag }
        return nil
    }

    var intValue: Int64? {
        switch self {
        case .unsigned(let u) where u <= UInt64(Int64.max): return Int64(u)
        case .negative(let n): return n
        default: return nil
        }
    }

    subscript(intKey: Int) -> CableCBORValue? {
        let target = CableCBORValue.int(intKey)
        return mapEntries?.first(where: { $0.0 == target })?.1
    }

    subscript(textKey: String) -> CableCBORValue? {
        let target = CableCBORValue.text(textKey)
        return mapEntries?.first(where: { $0.0 == target })?.1
    }

    static func == (lhs: CableCBORValue, rhs: CableCBORValue) -> Bool {
        switch (lhs, rhs) {
        case (.unsigned(let a), .unsigned(let b)): return a == b
        case (.negative(let a), .negative(let b)): return a == b
        case (.bytes(let a), .bytes(let b)): return a == b
        case (.text(let a), .text(let b)): return a == b
        case (.array(let a), .array(let b)): return a == b
        case (.map(let a), .map(let b)):
            guard a.count == b.count else { return false }
            return zip(a, b).allSatisfy { $0.0 == $1.0 && $0.1 == $1.1 }
        case (.bool(let a), .bool(let b)): return a == b
        case (.null, .null): return true
        default: return false
        }
    }
}

enum CableCBORError: Error, Equatable, Sendable {
    case truncated
    case trailingData
    case unsupportedAdditionalInfo(UInt8)
    case unsupportedSimpleValue(UInt8)
    case invalidUTF8
    case integerOutOfRange
    case nestingTooDeep
    case invalidPadding
}

/// Canonical CTAP2 CBOR encoder and decoder.
enum CableCBOR {
    static let postHandshakePaddingGranularity = 512
    private static let maxNestingDepth = 32

    static func encode(_ value: CableCBORValue) -> Data {
        var out = Data()
        encode(value, into: &out)
        return out
    }

    private static func encode(_ value: CableCBORValue, into out: inout Data) {
        switch value {
        case .unsigned(let u):
            appendHeader(major: 0, value: u, into: &out)
        case .negative(let n):
            // CBOR negative integer encodes (-1 - n).
            let encoded: UInt64 = n == Int64.min ? UInt64(Int64.max) : UInt64(-1 - n)
            appendHeader(major: 1, value: encoded, into: &out)
        case .bytes(let data):
            appendHeader(major: 2, value: UInt64(data.count), into: &out)
            out.append(data)
        case .text(let string):
            let utf8 = Data(string.utf8)
            appendHeader(major: 3, value: UInt64(utf8.count), into: &out)
            out.append(utf8)
        case .array(let items):
            appendHeader(major: 4, value: UInt64(items.count), into: &out)
            for item in items {
                encode(item, into: &out)
            }
        case .map(let entries):
            // CTAP2 canonical CBOR ordering (RFC 7049 §3.9):
            // shorter encoded key sorts first; equal lengths sort lexicographically by bytes.
            let encodedPairs: [(keyBytes: Data, valueBytes: Data)] = entries.map { (encode($0.0), encode($0.1)) }
            let sorted = encodedPairs.sorted { lhs, rhs in
                if lhs.keyBytes.count != rhs.keyBytes.count {
                    return lhs.keyBytes.count < rhs.keyBytes.count
                }
                return lhs.keyBytes.lexicographicallyPrecedes(rhs.keyBytes)
            }
            appendHeader(major: 5, value: UInt64(sorted.count), into: &out)
            for pair in sorted {
                out.append(pair.keyBytes)
                out.append(pair.valueBytes)
            }
        case .bool(let flag):
            out.append(flag ? 0xF5 : 0xF4)
        case .null:
            out.append(0xF6)
        }
    }

    private static func appendHeader(major: UInt8, value: UInt64, into out: inout Data) {
        let prefix = major << 5
        if value < 24 {
            out.append(prefix | UInt8(value))
        } else if value <= UInt64(UInt8.max) {
            out.append(prefix | 24)
            out.append(UInt8(value))
        } else if value <= UInt64(UInt16.max) {
            out.append(prefix | 25)
            var be = UInt16(value).bigEndian
            withUnsafeBytes(of: &be) { out.append(contentsOf: $0) }
        } else if value <= UInt64(UInt32.max) {
            out.append(prefix | 26)
            var be = UInt32(value).bigEndian
            withUnsafeBytes(of: &be) { out.append(contentsOf: $0) }
        } else {
            out.append(prefix | 27)
            var be = value.bigEndian
            withUnsafeBytes(of: &be) { out.append(contentsOf: $0) }
        }
    }

    static func decode(_ data: Data) throws -> CableCBORValue {
        var cursor = Cursor(bytes: [UInt8](data))
        let value = try cursor.readValue(depth: 0)
        guard cursor.remaining == 0 else {
            throw CableCBORError.trailingData
        }
        return value
    }

    /// Encodes a CBOR map using caBLEv2 v2.0 16-bit LE padded framing (512-byte granularity).
    static func encodePaddedMap(_ entries: [(CableCBORValue, CableCBORValue)], granularity: Int = postHandshakePaddingGranularity) -> Data {
        var encoded = encode(.map(entries))
        let minSize = encoded.count + 2
        let paddedSize = ((minSize + granularity - 1) / granularity) * granularity
        let numPaddingBytes = paddedSize - encoded.count - 2
        encoded.append(contentsOf: repeatElement(UInt8(0), count: numPaddingBytes))
        var padLenLE = UInt16(numPaddingBytes).littleEndian
        withUnsafeBytes(of: &padLenLE) { encoded.append(contentsOf: $0) }
        return encoded
    }

    /// Decodes a caBLEv2 post-handshake padded CBOR map (tries v2.0 16-bit LE padding first, then legacy 8-bit).
    static func decodePaddedMap(_ data: Data) -> CableCBORValue? {
        if let v16 = decodePaddedMap16(data) {
            return v16
        }
        return decodePaddedMap8(data)
    }

    private static func decodePaddedMap16(_ data: Data) -> CableCBORValue? {
        guard data.count >= 2 else { return nil }
        let bytes = [UInt8](data)
        let padLen = Int(UInt16(bytes[bytes.count - 2]) | (UInt16(bytes[bytes.count - 1]) << 8))
        guard padLen + 2 <= bytes.count else { return nil }
        let unpadded = Data(bytes[0..<(bytes.count - padLen - 2)])
        guard let decoded = try? decode(unpadded), decoded.mapEntries != nil else { return nil }
        return decoded
    }

    private static func decodePaddedMap8(_ data: Data) -> CableCBORValue? {
        guard !data.isEmpty else { return nil }
        let bytes = [UInt8](data)
        let padLen = Int(bytes[bytes.count - 1])
        guard padLen + 1 <= bytes.count else { return nil }
        let unpadded = Data(bytes[0..<(bytes.count - padLen - 1)])
        guard let decoded = try? decode(unpadded), decoded.mapEntries != nil else { return nil }
        return decoded
    }

    private struct Cursor {
        let bytes: [UInt8]
        var offset: Int = 0

        var remaining: Int { bytes.count - offset }

        mutating func readByte() throws -> UInt8 {
            guard offset < bytes.count else { throw CableCBORError.truncated }
            let b = bytes[offset]
            offset += 1
            return b
        }

        mutating func readBytes(_ count: Int) throws -> Data {
            guard count >= 0, remaining >= count else { throw CableCBORError.truncated }
            let slice = Data(bytes[offset..<(offset + count)])
            offset += count
            return slice
        }

        mutating func readArgument(_ info: UInt8) throws -> UInt64 {
            if info < 24 {
                return UInt64(info)
            }
            switch info {
            case 24:
                return UInt64(try readByte())
            case 25:
                let b0 = UInt64(try readByte())
                let b1 = UInt64(try readByte())
                return (b0 << 8) | b1
            case 26:
                var value: UInt64 = 0
                for _ in 0..<4 {
                    value = (value << 8) | UInt64(try readByte())
                }
                return value
            case 27:
                var value: UInt64 = 0
                for _ in 0..<8 {
                    value = (value << 8) | UInt64(try readByte())
                }
                return value
            default:
                throw CableCBORError.unsupportedAdditionalInfo(info)
            }
        }

        mutating func readValue(depth: Int) throws -> CableCBORValue {
            guard depth < maxNestingDepth else { throw CableCBORError.nestingTooDeep }
            let initial = try readByte()
            let major = initial >> 5
            let info = initial & 0x1F

            switch major {
            case 0:
                let u = try readArgument(info)
                return .unsigned(u)
            case 1:
                let u = try readArgument(info)
                guard u <= UInt64(Int64.max) else { throw CableCBORError.integerOutOfRange }
                return .negative(-1 - Int64(u))
            case 2:
                let len = try readArgument(info)
                guard len <= UInt64(remaining) else { throw CableCBORError.truncated }
                return .bytes(try readBytes(Int(len)))
            case 3:
                let len = try readArgument(info)
                guard len <= UInt64(remaining) else { throw CableCBORError.truncated }
                let raw = try readBytes(Int(len))
                guard let str = String(data: raw, encoding: .utf8) else { throw CableCBORError.invalidUTF8 }
                return .text(str)
            case 4:
                let count = try readArgument(info)
                guard count <= UInt64(remaining) else { throw CableCBORError.truncated }
                var items: [CableCBORValue] = []
                items.reserveCapacity(Int(count))
                for _ in 0..<Int(count) {
                    items.append(try readValue(depth: depth + 1))
                }
                return .array(items)
            case 5:
                let count = try readArgument(info)
                guard count <= UInt64(remaining) else { throw CableCBORError.truncated }
                var entries: [(CableCBORValue, CableCBORValue)] = []
                entries.reserveCapacity(Int(count))
                for _ in 0..<Int(count) {
                    let k = try readValue(depth: depth + 1)
                    let v = try readValue(depth: depth + 1)
                    entries.append((k, v))
                }
                return .map(entries)
            case 7:
                switch info {
                case 20: return .bool(false)
                case 21: return .bool(true)
                case 22: return .null
                default: throw CableCBORError.unsupportedSimpleValue(info)
                }
            default:
                throw CableCBORError.unsupportedAdditionalInfo(info)
            }
        }
    }
}
