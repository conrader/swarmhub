import CoreBluetooth
import Foundation
import os

/// Progress stages emitted during a live caBLEv2 hybrid assertion.
enum CableV2Progress: Equatable, Sendable {
    case scanningBLE
    case connectingTunnel(domain: String)
    case handshaking
    case waitingForConfirmation
    case completed
}

/// Errors raised by the native macOS CoreBluetooth + WebSocket caBLEv2 initiator.
enum CableV2Error: LocalizedError, Equatable, Sendable {
    case bluetoothUnauthorized
    case bluetoothPoweredOff
    case bluetoothUnsupported
    case invalidTunnelURL
    case tunnelConnectionFailed(String)
    case tunnelClosedUnexpectedly
    case handshakeFailed(String)
    case postHandshakeInvalid(String)
    case ctapNotSupported
    case ctapFailed(CableCTAP2Error)
    case cancelled

    var errorDescription: String? {
        switch self {
        case .bluetoothUnauthorized:
            return "Bluetooth access is denied. Enable Bluetooth for SwarmHub in System Settings → Privacy & Security → Bluetooth."
        case .bluetoothPoweredOff:
            return "Bluetooth is turned off on this Mac. Turn Bluetooth on to verify proximity with your iPhone."
        case .bluetoothUnsupported:
            return "Bluetooth Low Energy is not supported on this Mac."
        case .invalidTunnelURL:
            return "Could not build the FIDO hybrid tunnel URL from the iPhone’s Bluetooth broadcast."
        case .tunnelConnectionFailed(let detail):
            return "Could not connect to the FIDO passkey tunnel: \(detail)"
        case .tunnelClosedUnexpectedly:
            return "The connection to your iPhone closed before sign-in finished."
        case .handshakeFailed(let detail):
            return "Secure handshake with your iPhone failed: \(detail)"
        case .postHandshakeInvalid(let detail):
            return "Received invalid setup data from your iPhone: \(detail)"
        case .ctapNotSupported:
            return "The paired phone does not support FIDO2 passkey authentication."
        case .ctapFailed(let err):
            return err.localizedDescription
        case .cancelled:
            return "Sign-in was cancelled."
        }
    }

    var webAuthnErrorName: String {
        switch self {
        case .ctapFailed(let err):
            return err.webAuthnErrorName
        case .cancelled:
            return "AbortError"
        case .bluetoothUnauthorized, .bluetoothPoweredOff, .bluetoothUnsupported:
            return "NotAllowedError"
        default:
            return "NotAllowedError"
        }
    }
}

/// Native macOS CoreBluetooth scanner for FIDO2 Hybrid / caBLEv2 BLE advertisements (`0xFFF9` and `0xFDE2`).
///
/// Important macOS interoperability detail (verified against Chromium `device/fido/cable/v2_discovery.cc`):
/// iOS places `0xFFF9` in the BLE Service Data AD structure (`0x16`) rather than the Service UUIDs list (`0x02`/`0x03`).
/// Scanning with `withServices: nil` + `CBCentralManagerScanOptionAllowDuplicatesKey: true` and filtering
/// `CBAdvertisementDataServiceDataKey` in the delegate callback ensures iPhone adverts are reliably discovered.
final class CableBLEAdvertScanner: NSObject, CBCentralManagerDelegate, @unchecked Sendable {
    static var fidoServiceUUID: CBUUID { CBUUID(string: "FFF9") }
    static var googleServiceUUID: CBUUID { CBUUID(string: "FDE2") }

    private struct State {
        var eidKey: Data?
        var seenAdverts: Set<Data> = []
        var continuation: CheckedContinuation<CableEID.DecryptedEID, Error>?
        var cancelled = false // Monotonic: once set, never reset.
        var stopped = false
    }

    private let queue = DispatchQueue(label: "com.swarmhub.cablev2.ble", qos: .userInitiated)
    private let lock = OSAllocatedUnfairLock(initialState: State())
    private var centralManager: CBCentralManager?

    /// Extracts candidate 20-byte caBLEv2 service data payloads from CoreBluetooth advertisement data.
    static func extractCandidateAdverts(from advertisementData: [String: Any]) -> [Data] {
        guard let serviceData = advertisementData[CBAdvertisementDataServiceDataKey] as? [CBUUID: Data] else {
            return []
        }
        var candidates: [Data] = []
        for (uuid, data) in serviceData where data.count == CableEID.advertSize {
            if isCableServiceUUID(uuid) {
                candidates.append(data)
            }
        }
        return candidates
    }

    static func isCableServiceUUID(_ uuid: CBUUID) -> Bool {
        if uuid == fidoServiceUUID || uuid == googleServiceUUID {
            return true
        }
        let upper = uuid.uuidString.uppercased()
        return upper == "FFF9"
            || upper == "FDE2"
            || upper == "0000FFF9-0000-1000-8000-00805F9B34FB"
            || upper == "0000FDE2-0000-1000-8000-00805F9B34FB"
    }

    func waitForMatchingAdvert(eidKey: Data) async throws -> CableEID.DecryptedEID {
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let shouldCancel = lock.withLock { state -> Bool in
                    if state.cancelled || state.stopped || Task.isCancelled {
                        state.cancelled = true
                        state.stopped = true
                        return true
                    }
                    state.eidKey = eidKey
                    state.seenAdverts.removeAll()
                    state.continuation = continuation
                    return false
                }
                if shouldCancel {
                    continuation.resume(throwing: CableV2Error.cancelled)
                    return
                }

                // Check TCC authorization up front before creating CBCentralManager when already denied.
                switch CBCentralManager.authorization {
                case .denied, .restricted:
                    self.stop(with: CableV2Error.bluetoothUnauthorized)
                    return
                default:
                    break
                }

                queue.async { [weak self] in
                    guard let self else { return }
                    let alreadyStopped = self.lock.withLock { $0.stopped || $0.cancelled }
                    guard !alreadyStopped else { return }
                    let manager = CBCentralManager(
                        delegate: self,
                        queue: self.queue,
                        options: [CBCentralManagerOptionShowPowerAlertKey: false]
                    )
                    self.centralManager = manager
                    self.handleStateChange(manager)
                }
            }
        } onCancel: {
            self.stop(with: CableV2Error.cancelled, markCancelled: true)
        }
    }

    func stop(with error: Error? = nil, markCancelled: Bool = false) {
        let cont: CheckedContinuation<CableEID.DecryptedEID, Error>? = lock.withLock { state in
            if markCancelled {
                state.cancelled = true
            }
            state.stopped = true
            let c = state.continuation
            state.continuation = nil
            return c
        }
        queue.async { [weak self] in
            guard let self else { return }
            if let manager = self.centralManager {
                if manager.state == .poweredOn, manager.isScanning {
                    manager.stopScan()
                }
                manager.delegate = nil
                self.centralManager = nil
            }
        }
        if let cont {
            cont.resume(throwing: error ?? CableV2Error.cancelled)
        }
    }

    private func complete(with decrypted: CableEID.DecryptedEID) {
        let cont: CheckedContinuation<CableEID.DecryptedEID, Error>? = lock.withLock { state in
            state.stopped = true
            let c = state.continuation
            state.continuation = nil
            return c
        }
        if let manager = centralManager {
            if manager.state == .poweredOn, manager.isScanning {
                manager.stopScan()
            }
            manager.delegate = nil
            centralManager = nil
        }
        cont?.resume(returning: decrypted)
    }

    private func handleStateChange(_ central: CBCentralManager) {
        let isStopped = lock.withLock { $0.stopped }
        guard !isStopped else { return }

        switch central.state {
        case .poweredOn:
            central.scanForPeripherals(
                withServices: nil,
                options: [CBCentralManagerScanOptionAllowDuplicatesKey: true]
            )
        case .poweredOff:
            stop(with: CableV2Error.bluetoothPoweredOff)
        case .unauthorized:
            stop(with: CableV2Error.bluetoothUnauthorized)
        case .unsupported:
            stop(with: CableV2Error.bluetoothUnsupported)
        case .unknown, .resetting:
            break
        @unknown default:
            break
        }
    }

    func centralManagerDidUpdateState(_ central: CBCentralManager) {
        handleStateChange(central)
    }

    func centralManager(
        _ central: CBCentralManager,
        didDiscover peripheral: CBPeripheral,
        advertisementData: [String: Any],
        rssi RSSI: NSNumber
    ) {
        let candidates = Self.extractCandidateAdverts(from: advertisementData)
        guard !candidates.isEmpty else { return }

        for advert in candidates {
            let keyToCheck: Data? = lock.withLock { state in
                guard !state.stopped, let key = state.eidKey else { return nil }
                if state.seenAdverts.contains(advert) { return nil }
                state.seenAdverts.insert(advert)
                return key
            }
            guard let eidKey = keyToCheck else { continue }
            if let decrypted = CableEID.decrypt(advert: advert, eidKey: eidKey) {
                complete(with: decrypted)
                return
            }
        }
    }
}

/// Binary WebSocket tunnel abstraction so `CableV2Session` can run over `URLSessionWebSocketTask` in production
/// and an in-memory mock peer in unit tests.
protocol CableTunnelTransport: Sendable {
    func connect(url: URL, subprotocol: String) async throws
    func send(_ data: Data) async throws
    func receive() async throws -> Data
    func close() async
}

/// Production WebSocket tunnel transport backed by `URLSessionWebSocketTask` (`Sec-WebSocket-Protocol: fido.cable`).
final class URLSessionCableTunnelTransport: NSObject, CableTunnelTransport, URLSessionWebSocketDelegate, @unchecked Sendable {
    private struct State {
        var task: URLSessionWebSocketTask?
        var session: URLSession?
        var openContinuation: CheckedContinuation<Void, Error>?
        var cancelled = false // Monotonic: once set, never reset.
        var closed = false
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    func connect(url: URL, subprotocol: String) async throws {
        let config = URLSessionConfiguration.ephemeral
        config.httpCookieAcceptPolicy = .never
        config.httpShouldSetCookies = false
        config.waitsForConnectivity = false
        config.timeoutIntervalForRequest = 30

        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                let preCancelled = lock.withLock { state -> Bool in
                    if state.cancelled || state.closed || Task.isCancelled {
                        state.cancelled = true
                        state.closed = true
                        return true
                    }
                    return false
                }
                if preCancelled {
                    continuation.resume(throwing: CableV2Error.cancelled)
                    return
                }

                let session = URLSession(configuration: config, delegate: self, delegateQueue: nil)
                let task = session.webSocketTask(with: url, protocols: [subprotocol])

                let accepted = lock.withLock { state -> Bool in
                    if state.cancelled || state.closed || Task.isCancelled {
                        state.cancelled = true
                        state.closed = true
                        return false
                    }
                    state.session = session
                    state.task = task
                    state.openContinuation = continuation
                    return true
                }
                guard accepted else {
                    session.invalidateAndCancel()
                    continuation.resume(throwing: CableV2Error.cancelled)
                    return
                }
                task.resume()
            }
        } onCancel: {
            self.cancelAndClose()
        }
    }

    func send(_ data: Data) async throws {
        try await withTaskCancellationHandler {
            if Task.isCancelled {
                throw CableV2Error.cancelled
            }
            guard let task = lock.withLock({ state -> URLSessionWebSocketTask? in
                guard !state.closed && !state.cancelled else { return nil }
                return state.task
            }) else {
                throw (Task.isCancelled || lock.withLock { $0.cancelled })
                    ? CableV2Error.cancelled
                    : CableV2Error.tunnelClosedUnexpectedly
            }
            do {
                try await task.send(.data(data))
            } catch {
                if Task.isCancelled || lock.withLock({ $0.cancelled }) {
                    throw CableV2Error.cancelled
                }
                throw CableV2Error.tunnelConnectionFailed(error.localizedDescription)
            }
        } onCancel: {
            self.cancelAndClose()
        }
    }

    func receive() async throws -> Data {
        try await withTaskCancellationHandler {
            if Task.isCancelled {
                throw CableV2Error.cancelled
            }
            guard let task = lock.withLock({ state -> URLSessionWebSocketTask? in
                guard !state.closed && !state.cancelled else { return nil }
                return state.task
            }) else {
                throw (Task.isCancelled || lock.withLock { $0.cancelled })
                    ? CableV2Error.cancelled
                    : CableV2Error.tunnelClosedUnexpectedly
            }
            do {
                let message = try await task.receive()
                switch message {
                case .data(let data):
                    return data
                case .string(let text):
                    return Data(text.utf8)
                @unknown default:
                    throw CableV2Error.tunnelClosedUnexpectedly
                }
            } catch let err as CableV2Error {
                throw err
            } catch {
                if Task.isCancelled || lock.withLock({ $0.cancelled }) {
                    throw CableV2Error.cancelled
                }
                throw CableV2Error.tunnelClosedUnexpectedly
            }
        } onCancel: {
            self.cancelAndClose()
        }
    }

    private func closeSync(markCancelled: Bool) {
        let (task, session, openCont) = lock.withLock { state -> (URLSessionWebSocketTask?, URLSession?, CheckedContinuation<Void, Error>?) in
            if markCancelled {
                state.cancelled = true
            }
            state.closed = true
            let t = state.task
            let s = state.session
            let c = state.openContinuation
            state.task = nil
            state.session = nil
            state.openContinuation = nil
            return (t, s, c)
        }
        openCont?.resume(throwing: CableV2Error.cancelled)
        task?.cancel(with: .normalClosure, reason: nil)
        session?.invalidateAndCancel()
    }

    private func cancelAndClose() {
        closeSync(markCancelled: true)
    }

    func close() async {
        closeSync(markCancelled: false)
    }

    func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask, didOpenWithProtocol protocol: String?) {
        let cont = lock.withLock { state -> CheckedContinuation<Void, Error>? in
            let c = state.openContinuation
            state.openContinuation = nil
            return c
        }
        cont?.resume()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        let (cont, sessionToInvalidate) = lock.withLock { state -> (CheckedContinuation<Void, Error>?, URLSession?) in
            state.closed = true
            let c = state.openContinuation
            let s = state.session
            state.openContinuation = nil
            state.task = nil
            state.session = nil
            return (c, s)
        }
        (sessionToInvalidate ?? session).invalidateAndCancel()
        if let cont {
            if let error {
                cont.resume(throwing: CableV2Error.tunnelConnectionFailed(error.localizedDescription))
            } else {
                cont.resume(throwing: CableV2Error.tunnelClosedUnexpectedly)
            }
        }
    }
}

/// Complete caBLEv2 hybrid initiator session:
/// BLE advert discovery -> WebSocket tunnel -> Noise KNpsk0 -> post-handshake info -> CTAP2 0x02 getAssertion -> W3C JSON.
enum CableV2Session {
    enum MessageType: UInt8, Sendable {
        case shutdown = 0
        case ctap = 1
        case update = 2
        case json = 3
    }

    struct PostHandshakeInfo: Equatable, Sendable {
        let protocolRevision: Int // 1 = unpadded CBOR + MessageType framing, 0 = padded CBOR without MessageType byte
        let authenticatorInfo: CTAP2AuthenticatorInfo
        let supportsCTAP: Bool
    }

    /// Runs the full live session using CoreBluetooth and URLSessionWebSocketTask.
    static func runGetAssertion(
        qrSession: CableQR.QRSession,
        options: WebAuthnGetRequestOptions,
        origin: String,
        onProgress: @escaping @Sendable (CableV2Progress) -> Void
    ) async throws -> String {
        let scanner = CableBLEAdvertScanner()
        onProgress(.scanningBLE)
        let decryptedEID = try await scanner.waitForMatchingAdvert(eidKey: qrSession.eidKey)

        let transport = URLSessionCableTunnelTransport()
        return try await runGetAssertionOverTunnel(
            qrSession: qrSession,
            decryptedEID: decryptedEID,
            options: options,
            origin: origin,
            transport: transport,
            onProgress: onProgress
        )
    }

    /// Runs the tunnel + Noise + CTAP2 portion of the ceremony over an injectable `CableTunnelTransport`.
    static func runGetAssertionOverTunnel(
        qrSession: CableQR.QRSession,
        decryptedEID: CableEID.DecryptedEID,
        options: WebAuthnGetRequestOptions,
        origin: String,
        transport: any CableTunnelTransport,
        onProgress: @escaping @Sendable (CableV2Progress) -> Void
    ) async throws -> String {
        guard let domain = CableTunnelServer.decodeDomain(decryptedEID.components.tunnelServerDomain),
              let connectURL = CableTunnelServer.connectURL(
                  domain: decryptedEID.components.tunnelServerDomain,
                  routingID: decryptedEID.components.routingID,
                  tunnelID: qrSession.tunnelID
              ) else {
            throw CableV2Error.invalidTunnelURL
        }

        defer {
            Task { await transport.close() }
        }
        onProgress(.connectingTunnel(domain: domain))
        try await transport.connect(url: connectURL, subprotocol: CableTunnelServer.webSocketSubprotocol)

        onProgress(.handshaking)
        let psk = CableKeyDerivation.derivePSK(qrSecret: qrSession.qrSecret, decryptedEID: decryptedEID.plaintext)
        var initiator: CableHandshakeInitiator
        let initialMessage: Data
        do {
            initiator = try CableHandshakeInitiator(psk: psk, localIdentity: qrSession.identityPrivateKey)
            initialMessage = try initiator.buildInitialMessage()
        } catch {
            throw CableV2Error.handshakeFailed(error.localizedDescription)
        }

        try await transport.send(initialMessage)
        let handshakeResponse = try await transport.receive()

        var crypter: CableCrypter
        do {
            let result = try initiator.processResponse(handshakeResponse)
            crypter = result.crypter
        } catch {
            throw CableV2Error.handshakeFailed("Handshake response rejected (\(error)).")
        }

        // Receive & decode authenticator post-handshake info message.
        let postHandshakeCiphertext = try await transport.receive()
        let postHandshakePlaintext: Data
        do {
            postHandshakePlaintext = try crypter.decrypt(postHandshakeCiphertext)
        } catch {
            throw CableV2Error.postHandshakeInvalid("Failed to decrypt post-handshake message.")
        }

        let postInfo = try parsePostHandshakeInfo(postHandshakePlaintext)
        guard postInfo.supportsCTAP else {
            throw CableV2Error.ctapNotSupported
        }

        // Build clientDataJSON preserving the exact browser origin, hash it, and send CTAP2 0x02 getAssertion.
        let clientDataJSON = CollectedClientData.serialize(
            challengeBase64URL: options.challengeBase64URL,
            origin: origin,
            crossOrigin: options.crossOrigin
        )
        let clientDataHash = CollectedClientData.sha256Hash(of: clientDataJSON)
        let ctapCommand = CTAP2GetAssertion.encodeRequest(
            rpId: options.rpId,
            clientDataHash: clientDataHash,
            allowCredentials: options.allowCredentials,
            userVerification: options.userVerification,
            authenticatorSupportsUV: postInfo.authenticatorInfo.supportsUV
        )

        var wireRequest = Data()
        if postInfo.protocolRevision >= 1 {
            wireRequest.append(MessageType.ctap.rawValue)
        }
        wireRequest.append(ctapCommand)

        let encryptedRequest: Data
        do {
            encryptedRequest = try crypter.encrypt(wireRequest)
        } catch {
            throw CableV2Error.handshakeFailed("Failed to encrypt CTAP2 request.")
        }

        onProgress(.waitingForConfirmation)
        try await transport.send(encryptedRequest)

        // Read until we receive the CTAP2 reply (skipping any asynchronous kUpdate frames).
        let ctapResponsePayload = try await receiveCTAPReply(
            transport: transport,
            crypter: &crypter,
            protocolRevision: postInfo.protocolRevision
        )

        // Best-effort clean shutdown notification for protocol revision >= 1.
        if postInfo.protocolRevision >= 1,
           let shutdownFrame = try? crypter.encrypt(Data([MessageType.shutdown.rawValue])) {
            try? await transport.send(shutdownFrame)
        }

        let assertion: CTAP2GetAssertion.AssertionResult
        let responseJSON: String
        do {
            assertion = try CTAP2GetAssertion.decodeResponse(
                ctapResponsePayload,
                allowCredentials: options.allowCredentials
            )
            responseJSON = try CTAP2GetAssertion.makePublicKeyCredentialJSON(
                assertion: assertion,
                clientDataJSON: clientDataJSON
            )
        } catch let ctapError as CableCTAP2Error {
            throw CableV2Error.ctapFailed(ctapError)
        } catch {
            throw CableV2Error.ctapFailed(.malformedResponse(error.localizedDescription))
        }

        onProgress(.completed)
        return responseJSON
    }

    static func parsePostHandshakeInfo(_ plaintext: Data) throws -> PostHandshakeInfo {
        let protocolRevision: Int
        let decoded: CableCBORValue
        if let direct = try? CableCBOR.decode(plaintext), direct.mapEntries != nil {
            protocolRevision = 1
            decoded = direct
        } else if let padded = CableCBOR.decodePaddedMap(plaintext) {
            protocolRevision = 0
            decoded = padded
        } else {
            throw CableV2Error.postHandshakeInvalid("Malformed post-handshake CBOR map.")
        }

        var supportsCTAP = true
        if let featuresValue = decoded[3] {
            guard let featuresArray = featuresValue.arrayValue else {
                throw CableV2Error.postHandshakeInvalid("Invalid features field in post-handshake message.")
            }
            let names = featuresArray.compactMap(\.textValue)
            supportsCTAP = names.contains("ctap")
        }

        var authInfo = CTAP2AuthenticatorInfo()
        if supportsCTAP {
            guard let getInfoBytes = decoded[1]?.bytesValue, !getInfoBytes.isEmpty else {
                throw CableV2Error.postHandshakeInvalid("Missing getInfo bytes in post-handshake message.")
            }
            authInfo = CTAP2AuthenticatorInfo.decode(from: getInfoBytes)
        }

        return PostHandshakeInfo(
            protocolRevision: protocolRevision,
            authenticatorInfo: authInfo,
            supportsCTAP: supportsCTAP
        )
    }

    private static func receiveCTAPReply(
        transport: any CableTunnelTransport,
        crypter: inout CableCrypter,
        protocolRevision: Int
    ) async throws -> Data {
        for _ in 0..<16 {
            let ciphertext = try await transport.receive()
            let plaintext: Data
            do {
                plaintext = try crypter.decrypt(ciphertext)
            } catch {
                throw CableV2Error.handshakeFailed("Failed to decrypt tunnel reply.")
            }

            if protocolRevision < 1 {
                return plaintext
            }

            guard let typeByte = plaintext.first,
                  let msgType = MessageType(rawValue: typeByte) else {
                throw CableV2Error.postHandshakeInvalid("Invalid caBLEv2 message type.")
            }
            let body = Data(plaintext.dropFirst())
            switch msgType {
            case .ctap:
                return body
            case .update:
                // Authenticators may send linking update frames asynchronously; ignore and keep waiting.
                continue
            case .shutdown:
                throw CableV2Error.tunnelClosedUnexpectedly
            case .json:
                throw CableV2Error.postHandshakeInvalid("Unexpected JSON frame during CTAP2 exchange.")
            }
        }
        throw CableV2Error.tunnelClosedUnexpectedly
    }
}
