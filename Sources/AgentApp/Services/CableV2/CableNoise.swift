import CryptoKit
import Foundation

enum CableNoiseError: Error, Equatable, Sendable {
    case invalidPSKLength
    case invalidMessageLength
    case invalidPeerPublicKey
    case decryptionFailed
    case nonEmptyHandshakePayload
    case sequenceOverflow
    case invalidPadding
}

/// Noise Protocol symmetric state matching Chromium `device/fido/cable/noise.cc`.
/// Note: Handshake AEAD nonces place the big-endian uint32 counter in bytes `0..<4` (first 4 bytes),
/// whereas post-handshake `CableCrypter` places the counter in bytes `8..<12` (last 4 bytes).
struct CableNoiseState: Sendable {
    static let knPsk0ProtocolName = "Noise_KNpsk0_P256_AESGCM_SHA256"

    private(set) var chainingKey: Data
    private(set) var handshakeHash: Data
    private var symmetricKey: Data
    private var symmetricNonce: UInt32 = 0

    init(protocolName: String = CableNoiseState.knPsk0ProtocolName) {
        let nameBytes = Data(protocolName.utf8)
        var ck = Data(repeating: 0, count: 32)
        if nameBytes.count <= 32 {
            ck.replaceSubrange(0..<nameBytes.count, with: nameBytes)
        } else {
            ck = Data(SHA256.hash(data: nameBytes))
        }
        self.chainingKey = ck
        self.handshakeHash = ck
        self.symmetricKey = Data(repeating: 0, count: 32)
    }

    mutating func mixHash(_ input: Data) {
        var sha = SHA256()
        sha.update(data: handshakeHash)
        sha.update(data: input)
        handshakeHash = Data(sha.finalize())
    }

    mutating func mixKey(_ ikm: Data) {
        let output = CableHKDF.derive(ikm: ikm, salt: chainingKey, info: Data(), outputLength: 64)
        chainingKey = Data(output.prefix(32))
        initializeKey(Data(output.suffix(32)))
    }

    mutating func mixKeyAndHash(_ ikm: Data) {
        let output = CableHKDF.derive(ikm: ikm, salt: chainingKey, info: Data(), outputLength: 96)
        chainingKey = Data(output[0..<32])
        mixHash(Data(output[32..<64]))
        initializeKey(Data(output[64..<96]))
    }

    mutating func encryptAndHash(_ plaintext: Data) throws -> Data {
        let nonceData = makeHandshakeNonce(symmetricNonce)
        symmetricNonce &+= 1
        let nonce = try AES.GCM.Nonce(data: nonceData)
        let sealed = try AES.GCM.seal(
            plaintext,
            using: SymmetricKey(data: symmetricKey),
            nonce: nonce,
            authenticating: handshakeHash
        )
        var combined = Data()
        combined.reserveCapacity(sealed.ciphertext.count + sealed.tag.count)
        combined.append(sealed.ciphertext)
        combined.append(sealed.tag)
        mixHash(combined)
        return combined
    }

    mutating func decryptAndHash(_ ciphertextWithTag: Data) throws -> Data {
        guard ciphertextWithTag.count >= 16 else { throw CableNoiseError.decryptionFailed }
        let nonceData = makeHandshakeNonce(symmetricNonce)
        symmetricNonce &+= 1
        let nonce = try AES.GCM.Nonce(data: nonceData)
        let ct = Data(ciphertextWithTag.prefix(ciphertextWithTag.count - 16))
        let tag = Data(ciphertextWithTag.suffix(16))
        let box = try AES.GCM.SealedBox(nonce: nonce, ciphertext: ct, tag: tag)
        let plaintext: Data
        do {
            plaintext = try AES.GCM.open(
                box,
                using: SymmetricKey(data: symmetricKey),
                authenticating: handshakeHash
            )
        } catch {
            throw CableNoiseError.decryptionFailed
        }
        mixHash(ciphertextWithTag)
        return plaintext
    }

    func trafficKeys() -> (first: Data, second: Data) {
        let output = CableHKDF.derive(ikm: Data(), salt: chainingKey, info: Data(), outputLength: 64)
        return (Data(output.prefix(32)), Data(output.suffix(32)))
    }

    private mutating func initializeKey(_ key: Data) {
        symmetricKey = key
        symmetricNonce = 0
    }

    private func makeHandshakeNonce(_ counter: UInt32) -> Data {
        var nonce = Data(repeating: 0, count: 12)
        var be = counter.bigEndian
        withUnsafeBytes(of: &be) { bytes in
            nonce.replaceSubrange(0..<4, with: bytes)
        }
        return nonce
    }
}

/// Post-handshake bidirectional padded AES-256-GCM traffic crypter (Chromium `Crypter` in `v2_handshake.cc`).
struct CableCrypter: Sendable {
    static let paddingGranularity = 32
    static let maxSequence: UInt32 = (1 << 24) - 1

    let readKey: Data
    let writeKey: Data
    private(set) var readSequence: UInt32 = 0
    private(set) var writeSequence: UInt32 = 0

    init(readKey: Data, writeKey: Data) {
        precondition(readKey.count == 32 && writeKey.count == 32)
        self.readKey = readKey
        self.writeKey = writeKey
    }

    mutating func encrypt(_ plaintext: Data) throws -> Data {
        guard writeSequence <= Self.maxSequence else { throw CableNoiseError.sequenceOverflow }
        let minSize = plaintext.count + 1
        let paddedSize = ((minSize + Self.paddingGranularity - 1) / Self.paddingGranularity) * Self.paddingGranularity
        let numZeros = paddedSize - plaintext.count - 1
        precondition(numZeros < 256)

        var padded = Data()
        padded.reserveCapacity(paddedSize)
        padded.append(plaintext)
        if numZeros > 0 {
            padded.append(contentsOf: repeatElement(UInt8(0), count: numZeros))
        }
        padded.append(UInt8(numZeros))

        let nonce = try AES.GCM.Nonce(data: Self.constructNonce(writeSequence))
        writeSequence += 1

        let sealed = try AES.GCM.seal(
            padded,
            using: SymmetricKey(data: writeKey),
            nonce: nonce,
            authenticating: Data()
        )
        var out = Data()
        out.reserveCapacity(sealed.ciphertext.count + sealed.tag.count)
        out.append(sealed.ciphertext)
        out.append(sealed.tag)
        return out
    }

    mutating func decrypt(_ ciphertextWithTag: Data) throws -> Data {
        guard readSequence <= Self.maxSequence else { throw CableNoiseError.sequenceOverflow }
        guard ciphertextWithTag.count >= 16 else { throw CableNoiseError.decryptionFailed }

        let nonce = try AES.GCM.Nonce(data: Self.constructNonce(readSequence))
        let ct = Data(ciphertextWithTag.prefix(ciphertextWithTag.count - 16))
        let tag = Data(ciphertextWithTag.suffix(16))
        let box = try AES.GCM.SealedBox(nonce: nonce, ciphertext: ct, tag: tag)
        let padded: Data
        do {
            padded = try AES.GCM.open(
                box,
                using: SymmetricKey(data: readKey),
                authenticating: Data()
            )
        } catch {
            throw CableNoiseError.decryptionFailed
        }
        readSequence += 1

        guard !padded.isEmpty else { throw CableNoiseError.invalidPadding }
        let paddingLength = Int(padded[padded.count - 1])
        guard paddingLength + 1 <= padded.count else { throw CableNoiseError.invalidPadding }
        return Data(padded.prefix(padded.count - paddingLength - 1))
    }

    private static func constructNonce(_ counter: UInt32) -> Data {
        var nonce = Data(repeating: 0, count: 12)
        var be = counter.bigEndian
        withUnsafeBytes(of: &be) { bytes in
            nonce.replaceSubrange(8..<12, with: bytes)
        }
        return nonce
    }
}

/// Noise `KNpsk0` handshake initiator for QR-based caBLEv2 sessions (macOS client -> iPhone authenticator).
struct CableHandshakeInitiator: Sendable {
    static let uncompressedP256Length = 65
    static let messageLength = uncompressedP256Length + 16 // 81 bytes

    private var noise = CableNoiseState(protocolName: CableNoiseState.knPsk0ProtocolName)
    private let psk: Data
    private let localIdentity: P256.KeyAgreement.PrivateKey
    private let ephemeralKey: P256.KeyAgreement.PrivateKey

    init(
        psk: Data,
        localIdentity: P256.KeyAgreement.PrivateKey,
        ephemeralKey: P256.KeyAgreement.PrivateKey = P256.KeyAgreement.PrivateKey()
    ) throws {
        guard psk.count == CableKeyDerivation.pskSize else {
            throw CableNoiseError.invalidPSKLength
        }
        self.psk = psk
        self.localIdentity = localIdentity
        self.ephemeralKey = ephemeralKey
    }

    mutating func buildInitialMessage() throws -> Data {
        // KNpsk0 prologue = [0x01] (QR handshake).
        noise.mixHash(Data([0x01]))
        noise.mixHash(localIdentity.publicKey.x963Representation)
        noise.mixKeyAndHash(psk)

        let ePub = ephemeralKey.publicKey.x963Representation
        noise.mixHash(ePub)
        noise.mixKey(ePub)

        let ciphertext = try noise.encryptAndHash(Data())
        var msg = Data()
        msg.reserveCapacity(ePub.count + ciphertext.count)
        msg.append(ePub)
        msg.append(ciphertext)
        return msg
    }

    mutating func processResponse(_ response: Data) throws -> (crypter: CableCrypter, handshakeHash: Data) {
        guard response.count == Self.messageLength else {
            throw CableNoiseError.invalidMessageLength
        }
        let peerPointBytes = Data(response.prefix(Self.uncompressedP256Length))
        let ciphertext = Data(response.suffix(16))

        let peerPublicKey: P256.KeyAgreement.PublicKey
        do {
            peerPublicKey = try P256.KeyAgreement.PublicKey(x963Representation: peerPointBytes)
        } catch {
            throw CableNoiseError.invalidPeerPublicKey
        }

        let sharedEE = try ephemeralKey.sharedSecretFromKeyAgreement(with: peerPublicKey).withUnsafeBytes { Data($0) }
        let sharedSE = try localIdentity.sharedSecretFromKeyAgreement(with: peerPublicKey).withUnsafeBytes { Data($0) }

        noise.mixHash(peerPointBytes)
        noise.mixKey(peerPointBytes)
        noise.mixKey(sharedEE)
        noise.mixKey(sharedSE)

        let plaintext = try noise.decryptAndHash(ciphertext)
        guard plaintext.isEmpty else {
            throw CableNoiseError.nonEmptyHandshakePayload
        }

        let (writeKey, readKey) = noise.trafficKeys()
        return (CableCrypter(readKey: readKey, writeKey: writeKey), noise.handshakeHash)
    }
}

/// Noise `KNpsk0` handshake responder (simulates the iPhone authenticator side in unit tests).
enum CableHandshakeResponder {
    static func respond(
        psk: Data,
        peerIdentityX963: Data,
        initialMessage: Data,
        ephemeralKey: P256.KeyAgreement.PrivateKey = P256.KeyAgreement.PrivateKey()
    ) throws -> (response: Data, crypter: CableCrypter, handshakeHash: Data) {
        guard psk.count == CableKeyDerivation.pskSize else {
            throw CableNoiseError.invalidPSKLength
        }
        guard initialMessage.count == CableHandshakeInitiator.messageLength else {
            throw CableNoiseError.invalidMessageLength
        }

        let initiatorEphemeralBytes = Data(initialMessage.prefix(CableHandshakeInitiator.uncompressedP256Length))
        let ciphertext = Data(initialMessage.suffix(16))

        let initiatorEphemeralKey: P256.KeyAgreement.PublicKey
        let peerIdentityKey: P256.KeyAgreement.PublicKey
        do {
            initiatorEphemeralKey = try P256.KeyAgreement.PublicKey(x963Representation: initiatorEphemeralBytes)
            peerIdentityKey = try P256.KeyAgreement.PublicKey(x963Representation: peerIdentityX963)
        } catch {
            throw CableNoiseError.invalidPeerPublicKey
        }

        var noise = CableNoiseState(protocolName: CableNoiseState.knPsk0ProtocolName)
        noise.mixHash(Data([0x01]))
        noise.mixHash(peerIdentityX963)
        noise.mixKeyAndHash(psk)

        noise.mixHash(initiatorEphemeralBytes)
        noise.mixKey(initiatorEphemeralBytes)

        let decrypted = try noise.decryptAndHash(ciphertext)
        guard decrypted.isEmpty else {
            throw CableNoiseError.nonEmptyHandshakePayload
        }

        let responderEphemeralBytes = ephemeralKey.publicKey.x963Representation
        noise.mixHash(responderEphemeralBytes)
        noise.mixKey(responderEphemeralBytes)

        let sharedEE = try ephemeralKey.sharedSecretFromKeyAgreement(with: initiatorEphemeralKey).withUnsafeBytes { Data($0) }
        noise.mixKey(sharedEE)

        let sharedSE = try ephemeralKey.sharedSecretFromKeyAgreement(with: peerIdentityKey).withUnsafeBytes { Data($0) }
        noise.mixKey(sharedSE)

        let responseCiphertext = try noise.encryptAndHash(Data())
        var response = Data()
        response.reserveCapacity(responderEphemeralBytes.count + responseCiphertext.count)
        response.append(responderEphemeralBytes)
        response.append(responseCiphertext)

        let (readKey, writeKey) = noise.trafficKeys()
        return (response, CableCrypter(readKey: readKey, writeKey: writeKey), noise.handshakeHash)
    }
}
