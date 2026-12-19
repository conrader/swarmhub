import CommonCrypto
import CryptoKit
import Foundation
import Security

/// RFC 5869 HKDF-SHA256 implemented directly over CryptoKit HMAC<SHA256> so empty salt/ikm/info
/// match BoringSSL's `HKDF` identically in every edge case.
enum CableHKDF {
    static func derive(ikm: Data, salt: Data, info: Data, outputLength: Int) -> Data {
        precondition(outputLength >= 0 && outputLength <= 255 * 32)
        guard outputLength > 0 else { return Data() }

        let effectiveSalt = salt.isEmpty ? Data(repeating: 0, count: 32) : salt
        let prkMac = HMAC<SHA256>.authenticationCode(for: ikm, using: SymmetricKey(data: effectiveSalt))
        let prkKey = SymmetricKey(data: Data(prkMac))

        var output = Data()
        output.reserveCapacity(outputLength)
        var previous = Data()
        var counter: UInt8 = 1

        while output.count < outputLength {
            var hmac = HMAC<SHA256>(key: prkKey)
            if !previous.isEmpty {
                hmac.update(data: previous)
            }
            if !info.isEmpty {
                hmac.update(data: info)
            }
            hmac.update(data: Data([counter]))
            previous = Data(hmac.finalize())
            let needed = min(previous.count, outputLength - output.count)
            output.append(previous.prefix(needed))
            counter &+= 1
        }
        return output
    }
}

/// caBLEv2 / CTAP 2.2 derived value purpose constants (Chromium `device/fido/cable/v2_handshake.h`).
enum CableDerivedValueType: UInt32, Sendable {
    case eidKey = 1
    case tunnelID = 2
    case psk = 3
    case pairedSecret = 4
    case identityKeySeed = 5
    case perContactIDSecret = 6
}

enum CableKeyDerivation {
    static let eidKeySize = 64
    static let tunnelIDSize = 16
    static let pskSize = 32
    static let qrSecretSize = 16

    /// Derives a caBLEv2 sub-secret using HKDF-SHA256 with 4-byte little-endian `type` as info.
    static func derive(secret: Data, nonce: Data = Data(), type: CableDerivedValueType, length: Int) -> Data {
        var typeLE = type.rawValue.littleEndian
        let info = withUnsafeBytes(of: &typeLE) { Data($0) }
        return CableHKDF.derive(ikm: secret, salt: nonce, info: info, outputLength: length)
    }

    static func deriveEIDKey(qrSecret: Data) -> Data {
        derive(secret: qrSecret, nonce: Data(), type: .eidKey, length: eidKeySize)
    }

    static func deriveTunnelID(qrSecret: Data) -> Data {
        derive(secret: qrSecret, nonce: Data(), type: .tunnelID, length: tunnelIDSize)
    }

    /// Per Chromium `fido_tunnel_device.cc`, the salt for PSK derivation is the full 16-byte decrypted EID.
    static func derivePSK(qrSecret: Data, decryptedEID: Data) -> Data {
        derive(secret: qrSecret, nonce: decryptedEID, type: .psk, length: pskSize)
    }
}

/// Tunnel server domain decoding and WebSocket URL construction (Chromium `device/fido/cable/v2_handshake.cc`).
enum CableTunnelServer {
    static let assignedDomains: [String] = [
        "cable.ua5v.com", // 0: Google
        "cable.auth.com"  // 1: Apple
    ]

    static let webSocketSubprotocol = "fido.cable"

    static func isKnownDomainID(_ domain: UInt16) -> Bool {
        domain >= 256 || Int(domain) < assignedDomains.count
    }

    static func decodeDomain(_ domain: UInt16) -> String? {
        guard isKnownDomainID(domain) else { return nil }
        if domain < 256 {
            return assignedDomains[Int(domain)]
        }

        // [28-byte ASCII prefix][2-byte LE domain][1 NUL byte] -> 31 bytes total.
        var input = Data("caBLEv2 tunnel server domain".utf8)
        var domainLE = domain.littleEndian
        withUnsafeBytes(of: &domainLE) { input.append(contentsOf: $0) }
        input.append(0)
        precondition(input.count == 31)

        let digest = Data(SHA256.hash(data: input))
        var result: UInt64 = 0
        for i in 0..<8 {
            result |= UInt64(digest[i]) << (UInt64(i) * 8)
        }

        let tldIndex = Int(result & 3)
        result >>= 2

        let base32 = Array("abcdefghijklmnopqrstuvwxyz234567")
        var domainName = "cable."
        while result != 0 {
            domainName.append(base32[Int(result & 31)])
            result >>= 5
        }
        domainName.append(".")
        let tlds = ["com", "org", "net", "info"]
        domainName.append(tlds[tldIndex])
        return domainName
    }

    static func connectURL(domain: UInt16, routingID: Data, tunnelID: Data) -> URL? {
        guard routingID.count == CableEID.routingIDSize,
              tunnelID.count == CableKeyDerivation.tunnelIDSize,
              let host = decodeDomain(domain) else {
            return nil
        }
        let routingHex = hexUpper(routingID)
        let tunnelHex = hexUpper(tunnelID)
        return URL(string: "wss://\(host)/cable/connect/\(routingHex)/\(tunnelHex)")
    }

    static func hexUpper(_ data: Data) -> String {
        data.map { String(format: "%02X", $0) }.joined()
    }
}

/// BLE EID (Ephemeral Identifier) encryption/decryption and field packing.
/// Plaintext EID layout (16 bytes, per Chromium `v2_constants.h` & `v2_handshake.cc`):
/// - byte 0: reserved flags (`0x00`)
/// - bytes 1..10: nonce (10 bytes)
/// - bytes 11..13: routingID (3 bytes)
/// - bytes 14..15: tunnelServerDomain (2 bytes, little-endian UInt16)
/// Wire BLE advert layout (20 bytes):
/// - bytes 0..15: AES-256-ECB(eidKey[0..<32], plaintextEID)
/// - bytes 16..19: first 4 bytes of HMAC-SHA256(eidKey[32..<64], ciphertext)
enum CableEID {
    static let advertSize = 20
    static let plaintextSize = 16
    static let nonceSize = 10
    static let routingIDSize = 3

    struct Components: Equatable, Sendable {
        let nonce: Data              // 10 bytes
        let routingID: Data          // 3 bytes
        let tunnelServerDomain: UInt16
    }

    struct DecryptedEID: Equatable, Sendable {
        let plaintext: Data          // 16 bytes
        let components: Components
    }

    static func encodeComponents(_ components: Components) -> Data? {
        guard components.nonce.count == nonceSize,
              components.routingID.count == routingIDSize else {
            return nil
        }
        var out = Data()
        out.reserveCapacity(plaintextSize)
        out.append(0) // reserved flags byte
        out.append(components.nonce)
        out.append(components.routingID)
        var domainLE = components.tunnelServerDomain.littleEndian
        withUnsafeBytes(of: &domainLE) { out.append(contentsOf: $0) }
        return out
    }

    static func decodeComponents(_ plaintext: Data) -> Components? {
        guard plaintext.count == plaintextSize else { return nil }
        let bytes = [UInt8](plaintext)
        guard bytes[0] == 0 else { return nil }
        let nonce = Data(bytes[1..<(1 + nonceSize)])
        let routingStart = 1 + nonceSize
        let routingID = Data(bytes[routingStart..<(routingStart + routingIDSize)])
        let domainStart = routingStart + routingIDSize
        let domain = UInt16(bytes[domainStart]) | (UInt16(bytes[domainStart + 1]) << 8)
        guard CableTunnelServer.isKnownDomainID(domain) else { return nil }
        return Components(nonce: nonce, routingID: routingID, tunnelServerDomain: domain)
    }

    static func encrypt(plaintextEID: Data, eidKey: Data) -> Data? {
        guard plaintextEID.count == plaintextSize,
              eidKey.count == CableKeyDerivation.eidKeySize else {
            return nil
        }
        let aesKey = Data(eidKey.prefix(32))
        let hmacKey = Data(eidKey.suffix(32))
        guard let ciphertext = aes256ECB(operation: CCOperation(kCCEncrypt), key: aesKey, input: plaintextEID) else {
            return nil
        }
        let mac = Data(HMAC<SHA256>.authenticationCode(for: ciphertext, using: SymmetricKey(data: hmacKey)))
        var advert = Data()
        advert.reserveCapacity(advertSize)
        advert.append(ciphertext)
        advert.append(mac.prefix(4))
        return advert
    }

    static func decrypt(advert: Data, eidKey: Data) -> DecryptedEID? {
        guard advert.count == advertSize,
              eidKey.count == CableKeyDerivation.eidKeySize else {
            return nil
        }
        let ciphertext = Data(advert.prefix(plaintextSize))
        let tag = Data(advert.suffix(4))
        let aesKey = Data(eidKey.prefix(32))
        let hmacKey = Data(eidKey.suffix(32))

        let expectedMac = Data(HMAC<SHA256>.authenticationCode(for: ciphertext, using: SymmetricKey(data: hmacKey)))
        guard constantTimeEqual(Data(expectedMac.prefix(4)), tag) else {
            return nil
        }
        guard let plaintext = aes256ECB(operation: CCOperation(kCCDecrypt), key: aesKey, input: ciphertext) else {
            return nil
        }
        guard let components = decodeComponents(plaintext) else {
            return nil
        }
        return DecryptedEID(plaintext: plaintext, components: components)
    }

    private static func aes256ECB(operation: CCOperation, key: Data, input: Data) -> Data? {
        guard key.count == kCCKeySizeAES256, input.count == kCCBlockSizeAES128 else { return nil }
        var out = Data(count: kCCBlockSizeAES128)
        var outLength = 0
        let status = out.withUnsafeMutableBytes { outBuf in
            input.withUnsafeBytes { inBuf in
                key.withUnsafeBytes { keyBuf in
                    CCCrypt(
                        operation,
                        CCAlgorithm(kCCAlgorithmAES),
                        CCOptions(kCCOptionECBMode),
                        keyBuf.baseAddress,
                        kCCKeySizeAES256,
                        nil,
                        inBuf.baseAddress,
                        kCCBlockSizeAES128,
                        outBuf.baseAddress,
                        kCCBlockSizeAES128,
                        &outLength
                    )
                }
            }
        }
        guard status == kCCSuccess, outLength == kCCBlockSizeAES128 else { return nil }
        return out
    }

    private static func constantTimeEqual(_ a: Data, _ b: Data) -> Bool {
        guard a.count == b.count else { return false }
        var diff: UInt8 = 0
        for (x, y) in zip(a, b) {
            diff |= x ^ y
        }
        return diff == 0
    }
}

/// FIDO:/ hybrid QR payload encoder/decoder (CTAP 2.2 §11.4 / Chromium `device/fido/cable/v2_handshake.cc`).
enum CableQR {
    static let prefix = "FIDO:/"
    static let chunkSize = 7
    static let chunkDigits = 17
    private static let tailWidths = [0, 3, 5, 8, 10, 13, 15, 17]

    struct ParsedQR: Equatable, Sendable {
        let compressedPublicKey: Data // 33 bytes
        let uncompressedPublicKey: Data // 65 bytes (X9.63)
        let qrSecret: Data // 16 bytes
        let numKnownDomains: Int64
        let timestamp: Int64?
        let supportsLinking: Bool?
        let requestType: String
    }

    /// Holds ephemeral initiator keys and URI for one QR-initiated caBLEv2 ceremony.
    struct QRSession: Sendable {
        let identityPrivateKey: P256.KeyAgreement.PrivateKey
        let qrSecret: Data // 16 bytes
        let eidKey: Data // 64 bytes
        let tunnelID: Data // 16 bytes
        let qrURI: String
        let createdAt: Int64

        init(
            identityPrivateKey: P256.KeyAgreement.PrivateKey = P256.KeyAgreement.PrivateKey(),
            qrSecret: Data? = nil,
            timestamp: Int64 = Int64(Date().timeIntervalSince1970),
            requestType: String = "ga",
            supportsLinking: Bool = false
        ) {
            let secret = qrSecret ?? Self.randomBytes(count: CableKeyDerivation.qrSecretSize)
            precondition(secret.count == CableKeyDerivation.qrSecretSize)

            self.identityPrivateKey = identityPrivateKey
            self.qrSecret = secret
            self.eidKey = CableKeyDerivation.deriveEIDKey(qrSecret: secret)
            self.tunnelID = CableKeyDerivation.deriveTunnelID(qrSecret: secret)
            self.createdAt = timestamp
            self.qrURI = CableQR.encodeURI(
                compressedPublicKey: identityPrivateKey.publicKey.compressedRepresentation,
                qrSecret: secret,
                numAssignedDomains: CableTunnelServer.assignedDomains.count,
                timestamp: timestamp,
                supportsLinking: supportsLinking,
                requestType: requestType
            )
        }

        static func randomBytes(count: Int) -> Data {
            var bytes = [UInt8](repeating: 0, count: count)
            let status = SecRandomCopyBytes(kSecRandomDefault, count, &bytes)
            precondition(status == errSecSuccess, "SecRandomCopyBytes failed: \(status)")
            return Data(bytes)
        }
    }

    static func encodeURI(
        compressedPublicKey: Data,
        qrSecret: Data,
        numAssignedDomains: Int = CableTunnelServer.assignedDomains.count,
        timestamp: Int64 = Int64(Date().timeIntervalSince1970),
        supportsLinking: Bool = false,
        requestType: String = "ga"
    ) -> String {
        let map: [(CableCBORValue, CableCBORValue)] = [
            (.int(0), .bytes(compressedPublicKey)),
            (.int(1), .bytes(qrSecret)),
            (.int(2), .int(numAssignedDomains)),
            (.int(3), .int64(timestamp)),
            (.int(4), .bool(supportsLinking)),
            (.int(5), .text(requestType))
        ]
        let cbor = CableCBOR.encode(.map(map))
        return prefix + bytesToDigits(cbor)
    }

    static func parse(uri: String) -> ParsedQR? {
        guard uri.count >= prefix.count else { return nil }
        let head = uri.prefix(prefix.count)
        guard head.caseInsensitiveCompare(prefix) == .orderedSame else { return nil }
        let digits = String(uri.dropFirst(prefix.count))
        guard let cborBytes = digitsToBytes(digits),
              let decoded = try? CableCBOR.decode(cborBytes),
              decoded.mapEntries != nil else {
            return nil
        }

        guard let compressed = decoded[0]?.bytesValue,
              compressed.count == 33,
              let pubKey = try? P256.KeyAgreement.PublicKey(compressedRepresentation: compressed),
              let secret = decoded[1]?.bytesValue,
              secret.count == CableKeyDerivation.qrSecretSize else {
            return nil
        }

        var numKnownDomains: Int64 = 0
        if let v2 = decoded[2] {
            guard let n = v2.intValue else { return nil }
            numKnownDomains = n
        }

        let timestamp = decoded[3]?.intValue

        var supportsLinking: Bool?
        if let v4 = decoded[4] {
            guard let flag = v4.boolValue else { return nil }
            supportsLinking = flag
        }

        var requestType = "ga"
        if let v5 = decoded[5] {
            guard let str = v5.textValue else { return nil }
            requestType = str
        }

        return ParsedQR(
            compressedPublicKey: compressed,
            uncompressedPublicKey: pubKey.x963Representation,
            qrSecret: secret,
            numKnownDomains: numKnownDomains,
            timestamp: timestamp,
            supportsLinking: supportsLinking,
            requestType: requestType
        )
    }

    /// Converts raw bytes into base-10 digits in 7-byte little-endian chunks (17 digits per full chunk).
    static func bytesToDigits(_ data: Data) -> String {
        let bytes = [UInt8](data)
        var out = ""
        out.reserveCapacity(((bytes.count + chunkSize - 1) / chunkSize) * chunkDigits)
        var offset = 0
        while offset < bytes.count {
            let n = min(chunkSize, bytes.count - offset)
            var value: UInt64 = 0
            for i in 0..<n {
                value |= UInt64(bytes[offset + i]) << (UInt64(i) * 8)
            }
            let width = tailWidths[n]
            let decimal = String(value)
            if decimal.count < width {
                out.append(String(repeating: "0", count: width - decimal.count))
            }
            out.append(decimal)
            offset += n
        }
        return out
    }

    /// Reverses `bytesToDigits`, rejecting non-ASCII-digits, invalid tail lengths, or overflowing chunk values.
    static func digitsToBytes(_ digits: String) -> Data? {
        guard digits.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) }) else {
            return nil
        }
        var out = Data()
        var slice = Substring(digits)

        while slice.count >= chunkDigits {
            let chunkStr = slice.prefix(chunkDigits)
            guard let value = UInt64(chunkStr), (value >> (chunkSize * 8)) == 0 else {
                return nil
            }
            for i in 0..<chunkSize {
                out.append(UInt8((value >> (UInt64(i) * 8)) & 0xFF))
            }
            slice = slice.dropFirst(chunkDigits)
        }

        if !slice.isEmpty {
            let remainingBytes: Int
            switch slice.count {
            case 3: remainingBytes = 1
            case 5: remainingBytes = 2
            case 8: remainingBytes = 3
            case 10: remainingBytes = 4
            case 13: remainingBytes = 5
            case 15: remainingBytes = 6
            default: return nil
            }
            guard let value = UInt64(slice), (value >> (remainingBytes * 8)) == 0 else {
                return nil
            }
            for i in 0..<remainingBytes {
                out.append(UInt8((value >> (UInt64(i) * 8)) & 0xFF))
            }
        }

        return out
    }
}
