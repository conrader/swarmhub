import CoreBluetooth
import CryptoKit
import Foundation
import os
import Testing
@testable import AgentApp

private let cableRepoRoot = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()
    .deletingLastPathComponent()
    .deletingLastPathComponent()

private let cableTestBot = UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000CABA")!
private let cableBotPath = "/api/browser-boxes/2ffd6e56-0000-4000-8000-00000000caba"

private func makeMockClient(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "cable-secret", session: session), host)
}

private final class LockBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T
    init(_ value: T) { self.value = value }
    func withLock<R>(_ body: (inout T) -> R) -> R {
        lock.lock(); defer { lock.unlock() }
        return body(&value)
    }
}

private func hexData(_ hex: String) -> Data {
    let clean = hex.filter { !$0.isWhitespace }
    var data = Data()
    data.reserveCapacity(clean.count / 2)
    var index = clean.startIndex
    while index < clean.endIndex {
        let next = clean.index(index, offsetBy: 2)
        let byte = UInt8(clean[index..<next], radix: 16)!
        data.append(byte)
        index = next
    }
    return data
}

// MARK: - Info.plist Bluetooth TCC

@Test func infoPlistDeclaresBluetoothAlwaysUsageDescription() throws {
    let plistURL = cableRepoRoot.appendingPathComponent("Resources/Info.plist")
    let data = try Data(contentsOf: plistURL)
    let plist = try #require(
        PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any]
    )
    let desc = try #require(plist["NSBluetoothAlwaysUsageDescription"] as? String)
    #expect(!desc.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
    #expect(desc.localizedCaseInsensitiveContains("Bluetooth"))
    #expect(desc.localizedCaseInsensitiveContains("iPhone") || desc.localizedCaseInsensitiveContains("FIDO2"))
}

// MARK: - CBOR

@Test func cborCanonicalEncodingAndRoundtrip() throws {
    // Verify CTAP2 canonical key ordering: shorter encoded key first, then byte-wise lex.
    let map: CableCBORValue = .map([
        (.text("type"), .text("public-key")),
        (.text("uv"), .bool(true)),
        (.text("id"), .bytes(Data([0xDE, 0xAD]))),
        (.int(100), .int(-7)),
        (.int(2), .array([.int(0), .int(24), .int(256), .int(70_000), .null, .bool(false)])),
        (.int(0), .text("first"))
    ])
    let encoded = CableCBOR.encode(map)
    let decoded = try CableCBOR.decode(encoded)
    let entries = try #require(decoded.mapEntries)

    // Expected canonical order: 0 (1B), 2 (1B), 100 (2B), "id" (3B), "uv" (3B), "type" (5B).
    #expect(entries.map(\.0) == [
        .int(0),
        .int(2),
        .int(100),
        .text("id"),
        .text("uv"),
        .text("type")
    ])
    #expect(decoded[100]?.intValue == -7)
    #expect(decoded["id"]?.bytesValue == Data([0xDE, 0xAD]))
    #expect(decoded["uv"]?.boolValue == true)
    #expect(decoded[2]?.arrayValue?.count == 6)

    // Trailing data is rejected.
    #expect(throws: CableCBORError.trailingData) {
        _ = try CableCBOR.decode(encoded + Data([0x00]))
    }
    // Truncated input is rejected.
    #expect(throws: CableCBORError.truncated) {
        _ = try CableCBOR.decode(Data([0x45, 0x01, 0x02]))
    }
}

@Test func cborPaddedMapSupportsV20AndLegacy8Bit() throws {
    let emptyEncoded = CableCBOR.encodePaddedMap([])
    #expect(emptyEncoded.count == CableCBOR.postHandshakePaddingGranularity)
    let emptyDecoded = try #require(CableCBOR.decodePaddedMap(emptyEncoded))
    #expect(emptyDecoded.mapEntries?.isEmpty == true)

    let bigBlob = Data(repeating: 0x42, count: CableCBOR.postHandshakePaddingGranularity)
    let bigEncoded = CableCBOR.encodePaddedMap([(.int(1), .bytes(bigBlob))])
    #expect(bigEncoded.count == CableCBOR.postHandshakePaddingGranularity * 2)
    let bigDecoded = try #require(CableCBOR.decodePaddedMap(bigEncoded))
    #expect(bigDecoded[1]?.bytesValue == bigBlob)

    // Legacy 8-bit padding (Chromium EncodePaddedCBORMapOld).
    let raw = CableCBOR.encode(.map([(.int(1), .bytes(Data([1, 2, 3])))]))
    let padSize = 256
    let extra = padSize - raw.count
    var legacy = raw
    legacy.append(Data(repeating: 0, count: extra - 1))
    legacy.append(UInt8(extra - 1))
    let legacyDecoded = try #require(CableCBOR.decodePaddedMap(legacy))
    #expect(legacyDecoded[1]?.bytesValue == Data([1, 2, 3]))
}

// MARK: - FIDO:/ QR Digit Encoding & Payload

@Test func fidoQRDigitEncodingMatchesChromiumVectors() throws {
    // Exact Chromium v2_handshake_unittest.cc vector: {'a', 'b', 255} -> "16736865".
    #expect(CableQR.bytesToDigits(Data([UInt8(ascii: "a"), UInt8(ascii: "b"), 255])) == "16736865")
    #expect(CableQR.digitsToBytes("16736865") == Data([UInt8(ascii: "a"), UInt8(ascii: "b"), 255]))

    // Roundtrip all lengths 0...24.
    let sample = Data((0..<24).map { UInt8(($0 * 37 + 11) & 0xFF) })
    for len in 0...sample.count {
        let slice = Data(sample.prefix(len))
        let digits = CableQR.bytesToDigits(slice)
        #expect(CableQR.digitsToBytes(digits) == slice, "len=\(len)")
    }

    // Invalid inputs rejected.
    #expect(CableQR.digitsToBytes("abc") == nil)
    #expect(CableQR.digitsToBytes("999") == nil) // 999 > 0xFF for 1 byte
    #expect(CableQR.digitsToBytes("00") == nil)  // impossible tail length 2
    #expect(CableQR.digitsToBytes("0000") == nil) // impossible tail length 4
}

@Test func fidoQRSessionRoundtripAndFields() throws {
    let secret = Data((0..<16).map { UInt8($0 + 1) })
    let session = CableQR.QRSession(qrSecret: secret, timestamp: 1_760_000_000)

    #expect(session.qrURI.hasPrefix("FIDO:/"))
    #expect(session.eidKey.count == 64)
    #expect(session.tunnelID.count == 16)
    #expect(session.identityPrivateKey.publicKey.compressedRepresentation.count == 33)

    let parsed = try #require(CableQR.parse(uri: session.qrURI))
    #expect(parsed.compressedPublicKey == session.identityPrivateKey.publicKey.compressedRepresentation)
    #expect(parsed.uncompressedPublicKey == session.identityPrivateKey.publicKey.x963Representation)
    #expect(parsed.qrSecret == secret)
    #expect(parsed.numKnownDomains == 2)
    #expect(parsed.timestamp == 1_760_000_000)
    #expect(parsed.supportsLinking == false)
    #expect(parsed.requestType == "ga")

    // CoreImage QR code generator renders a valid image for FIDO:/ URI.
    let image = CableQRCodeRenderer.image(for: session.qrURI)
    #expect(image != nil)
    #expect((image?.size.width ?? 0) > 100)

    // Corrupted URI rejected.
    #expect(CableQR.parse(uri: "NOPE:/12345") == nil)
}

// MARK: - HKDF, EID AES/HMAC, and Tunnel Domain Decode

@Test func hkdfMatchesRFC5869TestCase1() {
    // RFC 5869 Appendix A.1 (SHA-256).
    let ikm = hexData("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b")
    let salt = hexData("000102030405060708090a0b0c")
    let info = hexData("f0f1f2f3f4f5f6f7f8f9")
    let expected = hexData("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865")
    #expect(CableHKDF.derive(ikm: ikm, salt: salt, info: info, outputLength: 42) == expected)
}

@Test func tunnelDomainDecodeMatchesChromiumVectors() throws {
    #expect(CableTunnelServer.decodeDomain(0) == "cable.ua5v.com")
    #expect(CableTunnelServer.decodeDomain(1) == "cable.auth.com")
    #expect(CableTunnelServer.decodeDomain(2) == nil)
    #expect(CableTunnelServer.decodeDomain(255) == nil)
    // Exact Chromium v2_handshake_unittest.cc hashed domain vector: KnownDomainID(266).
    #expect(CableTunnelServer.decodeDomain(266) == "cable.wufkweyy3uaxb.com")

    let url = try #require(
        CableTunnelServer.connectURL(
            domain: 1,
            routingID: Data([0x0A, 0x1B, 0x2C]),
            tunnelID: Data(repeating: 0xAB, count: 16)
        )
    )
    #expect(url.absoluteString == "wss://cable.auth.com/cable/connect/0A1B2C/ABABABABABABABABABABABABABABABAB")
}

@Test func eidEncryptDecryptAndValidation() throws {
    let qrSecret = Data(repeating: 0x5A, count: 16)
    let eidKey = CableKeyDerivation.deriveEIDKey(qrSecret: qrSecret)
    #expect(eidKey.count == 64)

    let components = CableEID.Components(
        nonce: Data([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]),
        routingID: Data([0xAA, 0xBB, 0xCC]),
        tunnelServerDomain: 1 // cable.auth.com
    )
    let plaintext = try #require(CableEID.encodeComponents(components))
    #expect(plaintext.count == 16)
    #expect(plaintext[0] == 0)

    let advert = try #require(CableEID.encrypt(plaintextEID: plaintext, eidKey: eidKey))
    #expect(advert.count == 20)

    let decrypted = try #require(CableEID.decrypt(advert: advert, eidKey: eidKey))
    #expect(decrypted.plaintext == plaintext)
    #expect(decrypted.components == components)

    // Tampered ciphertext rejected.
    var tamperedCT = advert
    tamperedCT[0] ^= 0x01
    #expect(CableEID.decrypt(advert: tamperedCT, eidKey: eidKey) == nil)

    // Tampered HMAC tag rejected.
    var tamperedMAC = advert
    tamperedMAC[19] ^= 0x80
    #expect(CableEID.decrypt(advert: tamperedMAC, eidKey: eidKey) == nil)

    // Non-zero reserved byte rejected.
    var nonZeroFlags = plaintext
    nonZeroFlags[0] = 0x01
    let badFlagsAdvert = try #require(CableEID.encrypt(plaintextEID: nonZeroFlags, eidKey: eidKey))
    #expect(CableEID.decrypt(advert: badFlagsAdvert, eidKey: eidKey) == nil)

    // Unknown assigned domain (255) rejected.
    let badDomainPlain = try #require(
        CableEID.encodeComponents(.init(nonce: components.nonce, routingID: components.routingID, tunnelServerDomain: 255))
    )
    let badDomainAdvert = try #require(CableEID.encrypt(plaintextEID: badDomainPlain, eidKey: eidKey))
    #expect(CableEID.decrypt(advert: badDomainAdvert, eidKey: eidKey) == nil)

    // BLE advert extraction recognizes 0xFFF9 and 0xFDE2 service data.
    let extracted = CableBLEAdvertScanner.extractCandidateAdverts(from: [
        CBAdvertisementDataServiceDataKey: [
            CBUUID(string: "FFF9"): advert,
            CBUUID(string: "180D"): Data(repeating: 0, count: 20)
        ]
    ])
    #expect(extracted == [advert])
}

// MARK: - Noise KNpsk0 + Crypter Roundtrip

@Test func noiseKNpsk0HandshakeAndBidirectionalCrypterRoundtrip() throws {
    let qrSession = CableQR.QRSession()
    let components = CableEID.Components(
        nonce: Data(repeating: 7, count: 10),
        routingID: Data([1, 2, 3]),
        tunnelServerDomain: 1
    )
    let plaintextEID = try #require(CableEID.encodeComponents(components))
    let psk = CableKeyDerivation.derivePSK(qrSecret: qrSession.qrSecret, decryptedEID: plaintextEID)

    var initiator = try CableHandshakeInitiator(psk: psk, localIdentity: qrSession.identityPrivateKey)
    let msg1 = try initiator.buildInitialMessage()
    #expect(msg1.count == 81)

    let responderResult = try CableHandshakeResponder.respond(
        psk: psk,
        peerIdentityX963: qrSession.identityPrivateKey.publicKey.x963Representation,
        initialMessage: msg1
    )
    #expect(responderResult.response.count == 81)

    let initiatorResult = try initiator.processResponse(responderResult.response)
    #expect(initiatorResult.handshakeHash == responderResult.handshakeHash)
    #expect(initiatorResult.crypter.readKey == responderResult.crypter.writeKey)
    #expect(initiatorResult.crypter.writeKey == responderResult.crypter.readKey)

    // Bidirectional Crypter roundtrip across message sizes 0...530 bytes (matches Chromium test).
    var clientCrypter = initiatorResult.crypter
    var phoneCrypter = responderResult.crypter
    var payload = Data()
    for i in 0..<530 {
        let ctToPhone = try clientCrypter.encrypt(payload)
        let ptAtPhone = try phoneCrypter.decrypt(ctToPhone)
        #expect(ptAtPhone == payload)

        // Tampered ciphertext rejected without advancing sequence number.
        var bad = ctToPhone
        bad[(13 * i) % bad.count] ^= 1
        #expect(throws: CableNoiseError.decryptionFailed) {
            _ = try phoneCrypter.decrypt(bad)
        }

        payload.append(UInt8(i & 0xFF))
    }

    // Wrong PSK fails handshake.
    var wrongPSK = psk
    wrongPSK[0] ^= 0xFF
    #expect(throws: CableNoiseError.decryptionFailed) {
        _ = try CableHandshakeResponder.respond(
            psk: wrongPSK,
            peerIdentityX963: qrSession.identityPrivateKey.publicKey.x963Representation,
            initialMessage: msg1
        )
    }

    // Wrong peer identity fails handshake.
    let otherKey = P256.KeyAgreement.PrivateKey()
    #expect(throws: CableNoiseError.decryptionFailed) {
        _ = try CableHandshakeResponder.respond(
            psk: psk,
            peerIdentityX963: otherKey.publicKey.x963Representation,
            initialMessage: msg1
        )
    }
}

// MARK: - CTAP2 GetAssertion Encode & W3C JSON Conversion

@Test func ctap2GetAssertionEncodeAndW3CResponseConversion() throws {
    let credId = Data([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
    let requestDetails = """
    {
      "challenge": "dGVzdC1jaGFsbGVuZ2UtMTIz",
      "rpId": "apple.com",
      "userVerification": "required",
      "allowCredentials": [
        { "type": "public-key", "id": "\(CableBase64URL.encode(credId))", "transports": ["hybrid", "internal"] }
      ]
    }
    """
    let options = try WebAuthnGetRequestOptions.parse(requestDetailsJSON: requestDetails)
    #expect(options.rpId == "apple.com")
    #expect(options.challengeBase64URL == "dGVzdC1jaGFsbGVuZ2UtMTIz")
    #expect(options.userVerification == "required")
    #expect(options.allowCredentials.count == 1)
    #expect(options.allowCredentials[0].rawId == credId)

    let origin = "https://idmsa.apple.com"
    let clientDataJSON = CollectedClientData.serialize(
        challengeBase64URL: options.challengeBase64URL,
        origin: origin
    )
    #expect(
        String(data: clientDataJSON, encoding: .utf8)
            == "{\"type\":\"webauthn.get\",\"challenge\":\"dGVzdC1jaGFsbGVuZ2UtMTIz\",\"origin\":\"https://idmsa.apple.com\",\"crossOrigin\":false}"
    )
    let clientDataHash = CollectedClientData.sha256Hash(of: clientDataJSON)
    #expect(clientDataHash.count == 32)

    let ctapRequest = CTAP2GetAssertion.encodeRequest(
        rpId: options.rpId,
        clientDataHash: clientDataHash,
        allowCredentials: options.allowCredentials,
        userVerification: options.userVerification,
        authenticatorSupportsUV: true
    )
    #expect(ctapRequest.first == 0x02)
    let reqCBOR = try CableCBOR.decode(Data(ctapRequest.dropFirst()))
    #expect(reqCBOR[1]?.textValue == "apple.com")
    #expect(reqCBOR[2]?.bytesValue == clientDataHash)
    #expect(reqCBOR[3]?.arrayValue?.count == 1)
    #expect(reqCBOR[3]?.arrayValue?.first?["id"]?.bytesValue == credId)
    #expect(reqCBOR[5]?["uv"]?.boolValue == true)

    // Decode CTAP2 response (with userHandle present).
    let authData = Data(repeating: 0xA5, count: 37)
    let sig = Data([0x30, 0x44, 0x02, 0x20, 0xAA, 0xBB])
    let userHandle = Data("user-42".utf8)
    let respMap: CableCBORValue = .map([
        (.int(1), .map([(.text("id"), .bytes(credId)), (.text("type"), .text("public-key"))])),
        (.int(2), .bytes(authData)),
        (.int(3), .bytes(sig)),
        (.int(4), .map([(.text("id"), .bytes(userHandle))]))
    ])
    var rawResp = Data([0x00])
    rawResp.append(CableCBOR.encode(respMap))

    let assertion = try CTAP2GetAssertion.decodeResponse(rawResp, allowCredentials: options.allowCredentials)
    #expect(assertion.credentialId == credId)
    #expect(assertion.authenticatorData == authData)
    #expect(assertion.signature == sig)
    #expect(assertion.userHandle == userHandle)

    let jsonStr = try CTAP2GetAssertion.makePublicKeyCredentialJSON(assertion: assertion, clientDataJSON: clientDataJSON)
    let parsed = try #require(
        try JSONSerialization.jsonObject(with: Data(jsonStr.utf8)) as? [String: Any]
    )
    #expect(parsed["id"] as? String == CableBase64URL.encode(credId))
    #expect(parsed["rawId"] as? String == CableBase64URL.encode(credId))
    #expect(parsed["type"] as? String == "public-key")
    #expect(parsed["authenticatorAttachment"] as? String == "cross-platform")
    #expect(parsed["clientExtensionResults"] as? [String: Any] != nil)
    let responseObj = try #require(parsed["response"] as? [String: Any])
    #expect(responseObj["clientDataJSON"] as? String == CableBase64URL.encode(clientDataJSON))
    #expect(responseObj["authenticatorData"] as? String == CableBase64URL.encode(authData))
    #expect(responseObj["signature"] as? String == CableBase64URL.encode(sig))
    #expect(responseObj["userHandle"] as? String == CableBase64URL.encode(userHandle))

    // Single-entry allowList fallback when credential (0x01) is omitted by authenticator.
    var omittedCredResp = Data([0x00])
    omittedCredResp.append(CableCBOR.encode(.map([
        (.int(2), .bytes(authData)),
        (.int(3), .bytes(sig))
    ])))
    let fallbackAssertion = try CTAP2GetAssertion.decodeResponse(omittedCredResp, allowCredentials: options.allowCredentials)
    #expect(fallbackAssertion.credentialId == credId)
    #expect(fallbackAssertion.userHandle == nil)

    // Non-zero CTAP2 status code maps to error.
    #expect(throws: CableCTAP2Error.authenticatorError(statusCode: 0x2E)) {
        _ = try CTAP2GetAssertion.decodeResponse(Data([0x2E]), allowCredentials: [])
    }
    #expect(CableCTAP2Error.authenticatorError(statusCode: 0x2E).webAuthnErrorName == "NotAllowedError")
}

// MARK: - End-to-End Simulated Peer Tunnel Session

private final class SimulatedIPhoneTunnelTransport: CableTunnelTransport, @unchecked Sendable {
    struct State {
        var connectedURL: URL?
        var connectedSubprotocol: String?
        var psk: Data
        var peerIdentityX963: Data
        var useV20Padding: Bool
        var sendUpdateBeforeReply: Bool
        var crypter: CableCrypter?
        var inbox: [Data] = []
        var receivedShutdown = false
        var closed = false
    }

    private let lock: OSAllocatedUnfairLock<State>
    let expectedCredentialId = Data([0xCA, 0xFE, 0xBA, 0xBE, 0x01, 0x02])
    let expectedAuthData = Data(repeating: 0x77, count: 37)
    let expectedSignature = Data([0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02])

    init(psk: Data, peerIdentityX963: Data, useV20Padding: Bool = false, sendUpdateBeforeReply: Bool = true) {
        self.lock = OSAllocatedUnfairLock(initialState: State(
            psk: psk,
            peerIdentityX963: peerIdentityX963,
            useV20Padding: useV20Padding,
            sendUpdateBeforeReply: sendUpdateBeforeReply
        ))
    }

    var connectedURL: URL? { lock.withLock { $0.connectedURL } }
    var connectedSubprotocol: String? { lock.withLock { $0.connectedSubprotocol } }
    var receivedShutdown: Bool { lock.withLock { $0.receivedShutdown } }

    func connect(url: URL, subprotocol: String) async throws {
        lock.withLock {
            $0.connectedURL = url
            $0.connectedSubprotocol = subprotocol
        }
    }

    func send(_ data: Data) async throws {
        try lock.withLock { state in
            if state.crypter == nil {
                // Handshake message 1 -> respond + enqueue post-handshake info.
                let res = try CableHandshakeResponder.respond(
                    psk: state.psk,
                    peerIdentityX963: state.peerIdentityX963,
                    initialMessage: data
                )
                var crypter = res.crypter
                state.inbox.append(res.response)

                let getInfo = CableCBOR.encode(.map([
                    (.int(1), .array([.text("FIDO_2_0"), .text("FIDO_2_1")])),
                    (.int(4), .map([(.text("uv"), .bool(true))]))
                ]))
                let postEntries: [(CableCBORValue, CableCBORValue)] = [
                    (.int(1), .bytes(getInfo)),
                    (.int(3), .array([.text("ctap")]))
                ]
                let postPayload = state.useV20Padding
                    ? CableCBOR.encodePaddedMap(postEntries)
                    : CableCBOR.encode(.map(postEntries))
                state.inbox.append(try crypter.encrypt(postPayload))
                state.crypter = crypter
                return
            }

            var crypter = state.crypter!
            let plaintext = try crypter.decrypt(data)
            let ctapBytes: Data
            if state.useV20Padding {
                ctapBytes = plaintext
            } else {
                let msgType = plaintext.first
                if msgType == CableV2Session.MessageType.shutdown.rawValue {
                    state.receivedShutdown = true
                    state.crypter = crypter
                    return
                }
                #expect(msgType == CableV2Session.MessageType.ctap.rawValue)
                ctapBytes = Data(plaintext.dropFirst())
            }

            // Validate CTAP2 0x02 request.
            #expect(ctapBytes.first == 0x02)
            let req = try CableCBOR.decode(Data(ctapBytes.dropFirst()))
            #expect(req[1]?.textValue == "apple.com")

            if !state.useV20Padding && state.sendUpdateBeforeReply {
                var updateFrame = Data([CableV2Session.MessageType.update.rawValue])
                updateFrame.append(CableCBOR.encode(.map([])))
                state.inbox.append(try crypter.encrypt(updateFrame))
            }

            var ctapReply = Data([0x00])
            ctapReply.append(CableCBOR.encode(.map([
                (.int(1), .map([(.text("id"), .bytes(expectedCredentialId)), (.text("type"), .text("public-key"))])),
                (.int(2), .bytes(expectedAuthData)),
                (.int(3), .bytes(expectedSignature))
            ])))

            let wireReply = state.useV20Padding
                ? ctapReply
                : Data([CableV2Session.MessageType.ctap.rawValue]) + ctapReply
            state.inbox.append(try crypter.encrypt(wireReply))
            state.crypter = crypter
        }
    }

    func receive() async throws -> Data {
        lock.withLock { state in
            state.inbox.removeFirst()
        }
    }

    func close() async {
        lock.withLock { $0.closed = true }
    }
}

@Test func cableV2SessionEndToEndOverSimulatedTunnel() async throws {
    for useV20 in [false, true] {
        let qrSession = CableQR.QRSession()
        let components = CableEID.Components(
            nonce: Data(repeating: 0x33, count: 10),
            routingID: Data([0x01, 0x02, 0x03]),
            tunnelServerDomain: 1
        )
        let plaintextEID = try #require(CableEID.encodeComponents(components))
        let decrypted = CableEID.DecryptedEID(plaintext: plaintextEID, components: components)
        let psk = CableKeyDerivation.derivePSK(qrSecret: qrSession.qrSecret, decryptedEID: plaintextEID)

        let transport = SimulatedIPhoneTunnelTransport(
            psk: psk,
            peerIdentityX963: qrSession.identityPrivateKey.publicKey.x963Representation,
            useV20Padding: useV20,
            sendUpdateBeforeReply: !useV20
        )
        let options = try WebAuthnGetRequestOptions.parse(
            requestDetailsJSON: "{\"challenge\":\"YWJjZGVm\",\"rpId\":\"apple.com\",\"userVerification\":\"preferred\"}"
        )

        let milestones = LockBox<[CableV2Progress]>([])
        let responseJSON = try await CableV2Session.runGetAssertionOverTunnel(
            qrSession: qrSession,
            decryptedEID: decrypted,
            options: options,
            origin: "https://idmsa.apple.com",
            transport: transport,
            onProgress: { stage in
                milestones.withLock { $0.append(stage) }
            }
        )

        #expect(transport.connectedSubprotocol == "fido.cable")
        #expect(transport.connectedURL?.host == "cable.auth.com")
        #expect(transport.receivedShutdown == !useV20)

        let parsedObj = try JSONSerialization.jsonObject(with: Data(responseJSON.utf8))
        let parsed = try #require(parsedObj as? [String: Any])
        #expect(parsed["id"] as? String == CableBase64URL.encode(transport.expectedCredentialId))
        #expect(parsed["authenticatorAttachment"] as? String == "cross-platform")
        let stages = milestones.withLock { $0 }
        #expect(stages.contains(.connectingTunnel(domain: "cable.auth.com")))
        #expect(stages.contains(.handshaking))
        #expect(stages.contains(.waitingForConfirmation))
        #expect(stages.contains(.completed))
    }
}

// MARK: - Phase 1 HTTP Client Endpoints

@Test func herdrClientIPhoneWebAuthnEndpointsMatchContract() async throws {
    let (client, host) = makeMockClient { request -> (Int, Any) in
        switch (request.httpMethod, request.url?.path) {
        case ("POST", cableBotPath + "/webauthn/iphone/start"):
            return (200, [
                "ceremony_id": "cer-123",
                "state": "armed",
                "expires_at_ms": 1_760_000_120_000
            ])
        case ("GET", cableBotPath + "/webauthn/iphone/status"):
            return (200, [
                "ceremony_id": "cer-123",
                "state": "request_ready",
                "expires_at_ms": 1_760_000_120_000,
                "request": [
                    "request_id": 42,
                    "kind": "get",
                    "request_details_json": "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\"}",
                    "origin": "https://idmsa.apple.com",
                    "rp_id": "apple.com"
                ]
            ])
        case ("POST", cableBotPath + "/webauthn/iphone/complete"):
            return (200, ["ok": true])
        case ("POST", cableBotPath + "/webauthn/iphone/cancel"):
            return (200, ["cancelled": true])
        default:
            return (404, Data())
        }
    }

    let started = try await client.startBrowserBoxIPhoneWebAuthn(bot: cableTestBot)
    #expect(started.ceremonyId == "cer-123")
    #expect(started.state == .armed)
    #expect(started.expiresAtMs == 1_760_000_120_000)

    let status = try await client.browserBoxIPhoneWebAuthnStatus(bot: cableTestBot)
    #expect(status.state == .requestReady)
    #expect(status.request?.requestId == .integer(42))
    #expect(status.request?.origin == "https://idmsa.apple.com")
    #expect(status.request?.rpId == "apple.com")

    try await client.completeBrowserBoxIPhoneWebAuthn(
        bot: cableTestBot,
        ceremonyId: "cer-123",
        requestId: .integer(42),
        responseJson: "{\"id\":\"abc\"}"
    )
    try await client.cancelBrowserBoxIPhoneWebAuthn(bot: cableTestBot, ceremonyId: "cer-123")

    let recorded = MockHTTPProtocol.recorded(host)
    #expect(recorded.count == 4)
    let completeBody = try #require(
        recorded[2].bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
    )
    #expect(completeBody["ceremony_id"] as? String == "cer-123")
    #expect((completeBody["request_id"] as? NSNumber)?.int64Value == 42)
    #expect(completeBody["response_json"] as? String == "{\"id\":\"abc\"}")

    let cancelBody = try #require(
        recorded[3].bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
    )
    #expect(cancelBody["ceremony_id"] as? String == "cer-123")

    // Older server 404 without JSON error maps to iphoneWebAuthnUnsupported.
    let (oldClient, _) = makeMockClient { _ in (404, Data()) }
    await #expect(throws: BrowserBox.Failure.iphoneWebAuthnUnsupported) {
        _ = try await oldClient.startBrowserBoxIPhoneWebAuthn(bot: cableTestBot)
    }
}

// MARK: - Ceremony ViewModel State Transitions

@MainActor @Test func iphoneSignInModelHappyPathTransitions() async throws {
    let pollCount = LockBox(0)
    let completedPayload = LockBox<(String, HerdrClient.WebAuthnRequestID, String?)?>(nil)
    let cancelCalled = LockBox(false)
    let autoDismissed = LockBox(false)

    let req = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .string("req-9"),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\"}",
        origin: "https://idmsa.apple.com",
        rpId: "apple.com"
    )

    let model = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(
                ceremonyId: "cer-happy",
                state: .armed,
                expiresAtMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000)
            )
        },
        fetchStatus: {
            let n = pollCount.withLock { count -> Int in
                count += 1
                return count
            }
            if n == 1 {
                return HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-happy", state: .armed)
            }
            return HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-happy", state: .requestReady, request: req)
        },
        submitCompletion: { ceremonyId, requestId, responseJson, error in
            #expect(error == nil)
            completedPayload.withLock { $0 = (ceremonyId, requestId, responseJson) }
        },
        sendCancel: { _ in
            cancelCalled.withLock { $0 = true }
        },
        runCableAssertion: { qrSession, options, origin, onProgress in
            #expect(qrSession.qrURI.hasPrefix("FIDO:/"))
            #expect(options.rpId == "apple.com")
            #expect(origin == "https://idmsa.apple.com")
            onProgress(.connectingTunnel(domain: "cable.auth.com"))
            onProgress(.waitingForConfirmation)
            return "{\"id\":\"cred-1\",\"type\":\"public-key\"}"
        }
    )
    model.pollInterval = .milliseconds(5)
    model.autoDismissDelay = .milliseconds(5)
    model.onAutoDismiss = { autoDismissed.withLock { $0 = true } }

    model.start()
    for _ in 0..<60 {
        if model.phase == .completed && autoDismissed.withLock({ $0 }) { break }
        try await Task.sleep(for: .milliseconds(10))
    }

    #expect(model.phase == .completed)
    #expect(completedPayload.withLock { $0?.0 } == "cer-happy")
    #expect(completedPayload.withLock { $0?.1 } == .string("req-9"))
    #expect(completedPayload.withLock { $0?.2 } == "{\"id\":\"cred-1\",\"type\":\"public-key\"}")
    #expect(cancelCalled.withLock { $0 } == false)
    #expect(autoDismissed.withLock { $0 } == true)
}

@MainActor @Test func iphoneSignInModelHandlesBluetoothErrorsAndCancelsOnDismiss() async throws {
    let cancelIds = LockBox<[String?]>([])
    let reportedError = LockBox<HerdrClient.IPhoneWebAuthnError?>(nil)

    let req = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .integer(7),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\"}",
        origin: "https://idmsa.apple.com",
        rpId: "apple.com"
    )

    // 1. Bluetooth unauthorized reports error to /complete and always calls /cancel.
    let model = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-bt", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-bt", state: .requestReady, request: req)
        },
        submitCompletion: { _, _, _, error in
            reportedError.withLock { $0 = error }
        },
        sendCancel: { id in
            cancelIds.withLock { $0.append(id) }
        },
        runCableAssertion: { _, _, _, _ in
            throw CableV2Error.bluetoothUnauthorized
        }
    )
    model.pollInterval = .milliseconds(5)
    model.start()

    for _ in 0..<80 {
        if case .failed = model.phase,
           reportedError.withLock({ $0 != nil }),
           !cancelIds.withLock({ $0.isEmpty }) {
            break
        }
        try await Task.sleep(for: .milliseconds(10))
    }

    if case .failed(let message) = model.phase {
        #expect(message.localizedCaseInsensitiveContains("Bluetooth"))
    } else {
        Issue.record("Expected failed state, got \(model.phase)")
    }
    #expect(model.bluetoothActionHint != nil)
    #expect(reportedError.withLock { $0?.name } == "NotAllowedError")
    #expect(cancelIds.withLock { $0 } == ["cer-bt"])

    // 2. Dismissing while waiting always invokes /cancel exactly once.
    let dismissCancels = LockBox<[String?]>([])
    let waitingModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-dismiss", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-dismiss", state: .armed)
        },
        submitCompletion: { _, _, _, _ in },
        sendCancel: { id in
            dismissCancels.withLock { $0.append(id) }
        },
        runCableAssertion: { _, _, _, _ in "" }
    )
    waitingModel.pollInterval = .milliseconds(50)
    waitingModel.start()
    for _ in 0..<40 {
        if waitingModel.phase == .waitingForPageTrigger { break }
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(waitingModel.phase == .waitingForPageTrigger)
    await waitingModel.cancelAndWait()
    #expect(waitingModel.phase == .cancelled)
    #expect(dismissCancels.withLock { $0 } == ["cer-dismiss"])
    #expect(BrowserBoxIPhoneSignInModel.formattedCountdown(120) == "2:00")
    #expect(BrowserBoxIPhoneSignInModel.formattedCountdown(5) == "0:05")
}

// MARK: - Review-7 Hardening Regression Tests

@MainActor @Test func failCeremonyRunsServerCallbacksInUncancelledTaskOnErrorAndTimeout() async throws {
    // 1. Error inside cableTask: submitCompletion and sendCancel must run with !Task.isCancelled.
    let errorCompletionCancelled = LockBox<Bool?>(nil)
    let errorCancelCancelled = LockBox<Bool?>(nil)
    let req = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .integer(101),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\"}",
        origin: "https://idmsa.apple.com",
        rpId: "apple.com"
    )

    let errorModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-err-uncancelled", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-err-uncancelled", state: .requestReady, request: req)
        },
        submitCompletion: { _, _, _, error in
            #expect(error != nil)
            errorCompletionCancelled.withLock { $0 = Task.isCancelled }
        },
        sendCancel: { _ in
            errorCancelCancelled.withLock { $0 = Task.isCancelled }
        },
        runCableAssertion: { _, _, _, _ in
            throw CableV2Error.bluetoothPoweredOff
        }
    )
    errorModel.pollInterval = .milliseconds(5)
    errorModel.start()

    for _ in 0..<80 {
        if errorCompletionCancelled.withLock({ $0 != nil }) && errorCancelCancelled.withLock({ $0 != nil }) {
            break
        }
        try await Task.sleep(for: .milliseconds(10))
    }

    #expect(errorCompletionCancelled.withLock { $0 } == false)
    #expect(errorCancelCancelled.withLock { $0 } == false)

    // 2. Timeout triggered from countdownTask while cableTask is waiting:
    //    both submitCompletion and sendCancel must observe !Task.isCancelled.
    let timeoutCompletionCancelled = LockBox<Bool?>(nil)
    let timeoutCancelCancelled = LockBox<Bool?>(nil)
    let fakeNow = LockBox(Date(timeIntervalSince1970: 1_760_000_000))
    let cableStarted = LockBox(false)

    let timeoutModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            // Expires 30s after fakeNow (within the 5..600s server expiry window).
            let expMs = Int64(fakeNow.withLock { $0 }.addingTimeInterval(30).timeIntervalSince1970 * 1000)
            return HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-timeout", state: .armed, expiresAtMs: expMs)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-timeout", state: .requestReady, request: req)
        },
        submitCompletion: { _, _, _, error in
            #expect(error?.name == "NotAllowedError")
            timeoutCompletionCancelled.withLock { $0 = Task.isCancelled }
        },
        sendCancel: { id in
            #expect(id == "cer-timeout")
            timeoutCancelCancelled.withLock { $0 = Task.isCancelled }
        },
        runCableAssertion: { _, _, _, _ in
            cableStarted.withLock { $0 = true }
            try await Task.sleep(for: .seconds(30))
            return ""
        }
    )
    timeoutModel.now = { fakeNow.withLock { $0 } }
    timeoutModel.pollInterval = .milliseconds(5)
    timeoutModel.countdownInterval = .milliseconds(10)
    timeoutModel.start()

    for _ in 0..<80 {
        if cableStarted.withLock({ $0 }) { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(cableStarted.withLock { $0 } == true)

    // Advance clock past expiry so countdownTask triggers failCeremony.
    fakeNow.withLock { $0 = $0.addingTimeInterval(40) }

    for _ in 0..<80 {
        if timeoutCompletionCancelled.withLock({ $0 != nil }) && timeoutCancelCancelled.withLock({ $0 != nil }) {
            break
        }
        try await Task.sleep(for: .milliseconds(10))
    }

    if case .failed(let msg) = timeoutModel.phase {
        #expect(msg.localizedCaseInsensitiveContains("timed out"))
    } else {
        Issue.record("Expected timeout failure, got \(timeoutModel.phase)")
    }
    #expect(timeoutCompletionCancelled.withLock { $0 } == false)
    #expect(timeoutCancelCancelled.withLock { $0 } == false)
}

private final class FailingConnectTransport: CableTunnelTransport, @unchecked Sendable {
    private let lock = OSAllocatedUnfairLock(initialState: false)
    var didClose: Bool { lock.withLock { $0 } }

    func connect(url: URL, subprotocol: String) async throws {
        throw CableV2Error.tunnelConnectionFailed("simulated connect failure")
    }
    func send(_ data: Data) async throws {}
    func receive() async throws -> Data { Data() }
    func close() async {
        lock.withLock { $0 = true }
    }
}

@Test func preCancelledBLEAndTunnelFailFastWithCancelledAndFailedConnectClosesTransport() async throws {
    // 1. Pre-cancelled BLE scanner resumes immediately with CableV2Error.cancelled.
    let scanner = CableBLEAdvertScanner()
    let bleTask = Task<CableEID.DecryptedEID, Error> {
        withUnsafeCurrentTask { $0?.cancel() }
        return try await scanner.waitForMatchingAdvert(eidKey: Data(repeating: 1, count: 64))
    }
    await #expect(throws: CableV2Error.cancelled) {
        _ = try await bleTask.value
    }

    // 2. Pre-cancelled URLSessionCableTunnelTransport.connect/send/receive fail immediately with cancelled.
    let transport = URLSessionCableTunnelTransport()
    let connectURL = try #require(URL(string: "wss://cable.auth.com/cable/connect/010203/00112233445566778899AABBCCDDEEFF"))
    let connectTask = Task<Void, Error> {
        withUnsafeCurrentTask { $0?.cancel() }
        try await transport.connect(url: connectURL, subprotocol: CableTunnelServer.webSocketSubprotocol)
    }
    await #expect(throws: CableV2Error.cancelled) {
        try await connectTask.value
    }
    let sendTask = Task<Void, Error> {
        withUnsafeCurrentTask { $0?.cancel() }
        try await transport.send(Data([1, 2, 3]))
    }
    await #expect(throws: CableV2Error.cancelled) {
        try await sendTask.value
    }
    let recvTask = Task<Data, Error> {
        withUnsafeCurrentTask { $0?.cancel() }
        return try await transport.receive()
    }
    await #expect(throws: CableV2Error.cancelled) {
        _ = try await recvTask.value
    }

    // 3. Failing transport.connect still invokes defer { transport.close() }.
    let qrSession = CableQR.QRSession()
    let components = CableEID.Components(
        nonce: Data(repeating: 0x11, count: 10),
        routingID: Data([0x01, 0x02, 0x03]),
        tunnelServerDomain: 1
    )
    let plaintextEID = try #require(CableEID.encodeComponents(components))
    let decrypted = CableEID.DecryptedEID(plaintext: plaintextEID, components: components)
    let failingTransport = FailingConnectTransport()
    let options = try WebAuthnGetRequestOptions.parse(
        requestDetailsJSON: "{\"challenge\":\"YWJj\",\"rpId\":\"apple.com\"}"
    )

    await #expect(throws: CableV2Error.tunnelConnectionFailed("simulated connect failure")) {
        _ = try await CableV2Session.runGetAssertionOverTunnel(
            qrSession: qrSession,
            decryptedEID: decrypted,
            options: options,
            origin: "https://idmsa.apple.com",
            transport: failingTransport,
            onProgress: { _ in }
        )
    }
    for _ in 0..<40 {
        if failingTransport.didClose { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(failingTransport.didClose == true)
}

@Test func webAuthnOriginAndRpIdValidationAndMalformedAllowCredentials() throws {
    // Origin / rpId validation rules
    #expect(WebAuthnOriginValidator.validate(origin: "https://apple.com", matchesRpId: "apple.com"))
    #expect(WebAuthnOriginValidator.validate(origin: "https://idmsa.apple.com", matchesRpId: "apple.com"))
    #expect(WebAuthnOriginValidator.validate(origin: "https://idmsa.apple.com:8443", matchesRpId: "Apple.COM"))
    #expect(WebAuthnOriginValidator.validate(origin: "  https://sub.bank.co.uk  ", matchesRpId: "bank.co.uk"))
    #expect(WebAuthnOriginValidator.validate(origin: "http://localhost:3000", matchesRpId: "localhost"))
    #expect(WebAuthnOriginValidator.validate(origin: "http://app.localhost:8080", matchesRpId: "localhost"))
    #expect(WebAuthnOriginValidator.validate(origin: "https://localhost", matchesRpId: "localhost"))

    // Rejections (fail closed)
    #expect(!WebAuthnOriginValidator.validate(origin: "http://apple.com", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://evil.com", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://evilapple.com", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://apple.com.evil.com", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://evil.com", matchesRpId: "com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://evil.co.uk", matchesRpId: "co.uk"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://apple.com/login", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://apple.com?x=1", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://apple.com#hash", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://user@apple.com", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "javascript:alert(1)", matchesRpId: "apple.com"))
    #expect(!WebAuthnOriginValidator.validate(origin: "file:///etc/passwd", matchesRpId: "localhost"))
    #expect(!WebAuthnOriginValidator.validate(origin: "https://127.0.0.1", matchesRpId: "127.0.0.1"))

    // Case-insensitive rpId agreement
    #expect(WebAuthnOriginValidator.rpIdsMatch("apple.com", "Apple.COM"))
    #expect(!WebAuthnOriginValidator.rpIdsMatch("apple.com", "evil.com"))

    // Malformed allowCredentials must fail closed instead of silently degrading to empty discoverable request.
    let badEntryPayloads = [
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":\"not-an-array\"}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[\"not-a-dict\"]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":\"public-key\"}]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":\"public-key\",\"id\":\"\"}]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":\"public-key\",\"id\":\"!!!\"}]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":\"public-key\",\"id\":\"AQID\"},{\"type\":\"public-key\",\"id\":\"!!!\"}]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":123,\"id\":\"AQID\"}]}",
        "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[{\"type\":\"public-key\",\"id\":\"AQID\",\"transports\":\"hybrid\"}]}"
    ]
    for payload in badEntryPayloads {
        #expect(throws: CableCTAP2Error.self) {
            _ = try WebAuthnGetRequestOptions.parse(requestDetailsJSON: payload)
        }
    }

    // Empty allowCredentials array remains valid (legitimate discoverable passkey request).
    let emptyAllow = try WebAuthnGetRequestOptions.parse(
        requestDetailsJSON: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"allowCredentials\":[]}"
    )
    #expect(emptyAllow.allowCredentials.isEmpty)
}

@MainActor @Test func iphoneSignInModelRejectsRpIdMismatchAndInvalidOriginAndDisplaysOptionsRpId() async throws {
    // 1. Mismatch between request.rpId and options.rpId fails closed with SecurityError and never runs caBLE.
    let mismatchReported = LockBox<HerdrClient.IPhoneWebAuthnError?>(nil)
    let mismatchCableRan = LockBox(false)
    let mismatchReq = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .integer(11),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"evil.com\"}",
        origin: "https://idmsa.apple.com",
        rpId: "apple.com"
    )
    let mismatchModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-mismatch", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-mismatch", state: .requestReady, request: mismatchReq)
        },
        submitCompletion: { _, _, _, error in
            mismatchReported.withLock { $0 = error }
        },
        sendCancel: { _ in },
        runCableAssertion: { _, _, _, _ in
            mismatchCableRan.withLock { $0 = true }
            return ""
        }
    )
    mismatchModel.pollInterval = .milliseconds(5)
    mismatchModel.start()

    for _ in 0..<80 {
        if case .failed = mismatchModel.phase,
           mismatchReported.withLock({ $0 != nil }) {
            break
        }
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(mismatchCableRan.withLock { $0 } == false)
    #expect(mismatchReported.withLock { $0?.name } == "SecurityError")

    // 2. Fallback remoteDesktopClientOverride origin with http:// (non-localhost) fails closed.
    let badOriginReported = LockBox<HerdrClient.IPhoneWebAuthnError?>(nil)
    let badOriginReq = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .integer(12),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"apple.com\",\"extensions\":{\"remoteDesktopClientOverride\":{\"origin\":\"http://apple.com\"}}}",
        origin: "   ",
        rpId: "apple.com"
    )
    let badOriginModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-bad-origin", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-bad-origin", state: .requestReady, request: badOriginReq)
        },
        submitCompletion: { _, _, _, error in
            badOriginReported.withLock { $0 = error }
        },
        sendCancel: { _ in },
        runCableAssertion: { _, _, _, _ in "" }
    )
    badOriginModel.pollInterval = .milliseconds(5)
    badOriginModel.start()

    for _ in 0..<80 {
        if case .failed = badOriginModel.phase,
           badOriginReported.withLock({ $0 != nil }) {
            break
        }
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(badOriginReported.withLock { $0?.name } == "SecurityError")

    // 3. Case-insensitively matching rpIds succeed, origin is trimmed, and UI displays exact options.rpId.
    let observedOrigin = LockBox<String?>(nil)
    let observedPhaseRpId = LockBox<String?>(nil)
    let observedPhaseOrigin = LockBox<String?>(nil)
    let casedReq = HerdrClient.IPhoneWebAuthnRequest(
        requestId: .integer(13),
        kind: "get",
        requestDetailsJson: "{\"challenge\":\"Y2hhbA\",\"rpId\":\"Apple.COM\"}",
        origin: "  https://idmsa.apple.com  ",
        rpId: "apple.com"
    )
    var casedModelRef: BrowserBoxIPhoneSignInModel?
    let casedModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-cased", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-cased", state: .requestReady, request: casedReq)
        },
        submitCompletion: { _, _, _, _ in },
        sendCancel: { _ in },
        runCableAssertion: { _, options, origin, _ in
            observedOrigin.withLock { $0 = origin }
            let phase = await MainActor.run { casedModelRef?.phase }
            if case .requestReady(let uiRpId, let uiOrigin, _, _) = phase {
                observedPhaseRpId.withLock { $0 = uiRpId }
                observedPhaseOrigin.withLock { $0 = uiOrigin }
            }
            #expect(options.rpId == "Apple.COM")
            return "{\"id\":\"ok\"}"
        }
    )
    casedModelRef = casedModel
    casedModel.pollInterval = .milliseconds(5)
    casedModel.autoDismissDelay = .milliseconds(5)
    casedModel.start()

    for _ in 0..<60 {
        if casedModel.phase == .completed { break }
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(casedModel.phase == .completed)
    #expect(observedOrigin.withLock { $0 } == "https://idmsa.apple.com")
    #expect(observedPhaseOrigin.withLock { $0 } == "https://idmsa.apple.com")
    #expect(observedPhaseRpId.withLock { $0 } == "Apple.COM")
}

@MainActor @Test func retryIsCancelledOnDismissAndDeduplicatesDoubleClick() async throws {
    // 1. Dismissing while retry()'s cancelIfNeeded() is in flight must not start a zombie ceremony.
    let startCount = LockBox(0)
    let cancelStarted = LockBox(false)
    let cancelContinuation = LockBox<CheckedContinuation<Void, Never>?>(nil)

    let model = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            startCount.withLock { $0 += 1 }
            return HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-retry-1", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-retry-1", state: .armed)
        },
        submitCompletion: { _, _, _, _ in },
        sendCancel: { _ in
            #expect(!Task.isCancelled)
            cancelStarted.withLock { $0 = true }
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                cancelContinuation.withLock { $0 = cont }
            }
        },
        runCableAssertion: { _, _, _, _ in "" }
    )
    model.pollInterval = .milliseconds(50)
    model.start()

    for _ in 0..<40 {
        if model.phase == .waitingForPageTrigger { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(startCount.withLock { $0 } == 1)

    // Trigger retry(), wait for sendCancel to suspend, then dismiss() before cancel finishes.
    model.retry()
    for _ in 0..<40 {
        if cancelStarted.withLock({ $0 }) { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(cancelStarted.withLock { $0 } == true)

    model.dismiss()
    // Release the pending /cancel call.
    cancelContinuation.withLock { cont in
        cont?.resume()
        cont = nil
    }
    try await Task.sleep(for: .milliseconds(50))

    // Must NOT have started a second ceremony after dismiss!
    #expect(startCount.withLock { $0 } == 1)
    #expect(model.phase == .cancelled)

    // 2. Double-clicking retry() while sendCancel is in flight starts only one new ceremony.
    let doubleStartCount = LockBox(0)
    let doubleCancelStarted = LockBox(false)
    let doubleCancelCont = LockBox<CheckedContinuation<Void, Never>?>(nil)

    let doubleModel = BrowserBoxIPhoneSignInModel(
        startCeremony: {
            let n = doubleStartCount.withLock { count -> Int in
                count += 1
                return count
            }
            return HerdrClient.IPhoneWebAuthnStartResponse(ceremonyId: "cer-dbl-\(n)", state: .armed, expiresAtMs: 0)
        },
        fetchStatus: {
            HerdrClient.IPhoneWebAuthnStatusResponse(ceremonyId: "cer-dbl", state: .armed)
        },
        submitCompletion: { _, _, _, _ in },
        sendCancel: { _ in
            doubleCancelStarted.withLock { $0 = true }
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                doubleCancelCont.withLock { $0 = cont }
            }
        },
        runCableAssertion: { _, _, _, _ in "" }
    )
    doubleModel.pollInterval = .milliseconds(50)
    doubleModel.start()
    for _ in 0..<40 {
        if doubleModel.phase == .waitingForPageTrigger { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    #expect(doubleStartCount.withLock { $0 } == 1)

    doubleModel.retry()
    for _ in 0..<40 {
        if doubleCancelStarted.withLock({ $0 }) { break }
        try await Task.sleep(for: .milliseconds(5))
    }
    // Second click while cancel is still pending.
    doubleModel.retry()

    doubleCancelCont.withLock { cont in
        cont?.resume()
        cont = nil
    }

    for _ in 0..<40 {
        if doubleStartCount.withLock({ $0 }) >= 2 && doubleModel.phase == .waitingForPageTrigger { break }
        try await Task.sleep(for: .milliseconds(10))
    }
    try await Task.sleep(for: .milliseconds(40))
    #expect(doubleStartCount.withLock { $0 } == 2)
    doubleModel.dismiss()
}

@Test func qrCodeRendererReusesCachedImageForSameURI() throws {
    let uri1 = "FIDO:/12345678901234567890"
    let uri2 = "FIDO:/99999999999999999999"
    let first = try #require(CableQRCodeRenderer.image(for: uri1))
    let second = try #require(CableQRCodeRenderer.image(for: uri1))
    let other = try #require(CableQRCodeRenderer.image(for: uri2))

    #expect(first === second)
    #expect(first !== other)
}
