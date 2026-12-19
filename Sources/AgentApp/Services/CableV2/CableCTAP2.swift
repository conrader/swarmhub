import CryptoKit
import Foundation

/// Unpadded RFC 4648 §5 Base64URL encoding and decoding used across WebAuthn JSON payloads.
enum CableBase64URL {
    static func encode(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    static func decode(_ string: String) -> Data? {
        var base64 = string
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        let remainder = base64.count % 4
        if remainder == 1 { return nil }
        if remainder > 0 {
            base64.append(String(repeating: "=", count: 4 - remainder))
        }
        return Data(base64Encoded: base64)
    }
}

/// Parsed `PublicKeyCredentialRequestOptions` from `chrome.webAuthenticationProxy.onGetRequest` (`request_details_json`).
struct WebAuthnGetRequestOptions: Equatable, Sendable {
    struct CredentialDescriptor: Equatable, Sendable {
        let type: String
        let rawId: Data
        let transports: [String]
    }

    let challengeBase64URL: String
    let rpId: String
    let allowCredentials: [CredentialDescriptor]
    let userVerification: String // "required", "preferred", "discouraged"
    let timeoutMs: Int?
    let remoteDesktopOriginOverride: String?
    let crossOrigin: Bool

    static func parse(
        requestDetailsJSON: String,
        fallbackRpId: String? = nil
    ) throws -> WebAuthnGetRequestOptions {
        guard let data = requestDetailsJSON.data(using: .utf8),
              let raw = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw CableCTAP2Error.invalidRequestDetails("Request details JSON is malformed.")
        }

        guard let challenge = raw["challenge"] as? String, !challenge.isEmpty else {
            throw CableCTAP2Error.invalidRequestDetails("Missing WebAuthn challenge.")
        }

        if let rawRpId = raw["rpId"], !(rawRpId is NSNull), !(rawRpId is String) {
            throw CableCTAP2Error.invalidRequestDetails("Malformed relying party ID (rpId).")
        }
        let rpId = ((raw["rpId"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)).flatMap {
            $0.isEmpty ? nil : $0
        } ?? fallbackRpId?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !rpId.isEmpty else {
            throw CableCTAP2Error.invalidRequestDetails("Missing relying party ID (rpId).")
        }

        var descriptors: [CredentialDescriptor] = []
        if let rawAllowCredentials = raw["allowCredentials"], !(rawAllowCredentials is NSNull) {
            guard let allowList = rawAllowCredentials as? [Any] else {
                throw CableCTAP2Error.invalidRequestDetails("Malformed allowCredentials list.")
            }
            for element in allowList {
                guard let item = element as? [String: Any],
                      let idStr = item["id"] as? String,
                      !idStr.isEmpty,
                      let rawId = CableBase64URL.decode(idStr), !rawId.isEmpty else {
                    throw CableCTAP2Error.invalidRequestDetails("Malformed credential descriptor in allowCredentials.")
                }
                let type: String
                if let rawType = item["type"], !(rawType is NSNull) {
                    guard let typeStr = rawType as? String, !typeStr.isEmpty else {
                        throw CableCTAP2Error.invalidRequestDetails("Malformed credential type in allowCredentials.")
                    }
                    type = typeStr
                } else {
                    type = "public-key"
                }
                let transports: [String]
                if let rawTransports = item["transports"], !(rawTransports is NSNull) {
                    guard let transportList = rawTransports as? [String] else {
                        throw CableCTAP2Error.invalidRequestDetails("Malformed credential transports in allowCredentials.")
                    }
                    transports = transportList
                } else {
                    transports = []
                }
                descriptors.append(CredentialDescriptor(type: type, rawId: rawId, transports: transports))
            }
        }

        let uvRaw = (raw["userVerification"] as? String)?.lowercased()
        let userVerification: String
        switch uvRaw {
        case "required", "preferred", "discouraged":
            userVerification = uvRaw!
        default:
            userVerification = "preferred"
        }

        let timeoutMs = raw["timeout"] as? Int

        var overrideOrigin: String?
        var crossOrigin = false
        if let extensions = raw["extensions"] as? [String: Any],
           let rdc = extensions["remoteDesktopClientOverride"] as? [String: Any] {
            if let origin = (rdc["origin"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
               !origin.isEmpty {
                overrideOrigin = origin
            }
            if let sameOrigin = rdc["sameOriginWithAncestors"] as? Bool {
                crossOrigin = !sameOrigin
            }
        }

        return WebAuthnGetRequestOptions(
            challengeBase64URL: challenge,
            rpId: rpId,
            allowCredentials: descriptors,
            userVerification: userVerification,
            timeoutMs: timeoutMs,
            remoteDesktopOriginOverride: overrideOrigin,
            crossOrigin: crossOrigin
        )
    }
}

/// Validates WebAuthn origin and RP ID agreement per W3C WebAuthn §5.1.2 / §7.1.
enum WebAuthnOriginValidator {
    /// Common multi-label public suffixes that must never be accepted as a registrable RP ID.
    private static let multiLabelPublicSuffixes: Set<String> = [
        "co.uk", "org.uk", "gov.uk", "ac.uk", "me.uk", "net.uk", "sch.uk",
        "com.au", "net.au", "org.au", "edu.au", "gov.au",
        "co.jp", "ne.jp", "or.jp", "go.jp", "ac.jp", "ed.jp", "gr.jp",
        "com.br", "net.br", "org.br", "gov.br",
        "co.nz", "net.nz", "org.nz", "govt.nz",
        "com.cn", "net.cn", "org.cn", "gov.cn",
        "co.kr", "or.kr", "ne.kr", "go.kr",
        "co.in", "net.in", "org.in", "gov.in",
        "com.mx", "com.sg", "com.tw", "com.hk", "co.za", "com.tr", "com.ar", "com.pl",
        "github.io", "appspot.com", "herokuapp.com", "pages.dev", "workers.dev",
        "vercel.app", "netlify.app", "web.app", "firebaseapp.com"
    ]

    /// Canonicalizes an RP ID for case-insensitive domain comparison.
    static func canonicalizeRpId(_ rpId: String) -> String {
        rpId.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    /// Returns true if two RP IDs agree canonically (case-insensitively).
    static func rpIdsMatch(_ lhs: String, _ rhs: String) -> Bool {
        let a = canonicalizeRpId(lhs)
        let b = canonicalizeRpId(rhs)
        return !a.isEmpty && a == b
    }

    /// Returns true if `domain` is a syntactically valid DNS host / RP ID (not an IP address, no scheme/port/path).
    static func isValidDomain(_ domain: String) -> Bool {
        guard !domain.isEmpty, domain.count <= 253 else { return false }
        guard !domain.hasPrefix("."), !domain.hasSuffix(".") else { return false }
        let labels = domain.split(separator: ".", omittingEmptySubsequences: false)
        guard !labels.isEmpty else { return false }

        var allNumericLabels = true
        for label in labels {
            guard !label.isEmpty, label.count <= 63 else { return false }
            guard !label.hasPrefix("-"), !label.hasSuffix("-") else { return false }
            var labelAllDigits = true
            for scalar in label.unicodeScalars {
                let isDigit = scalar.value >= 0x30 && scalar.value <= 0x39
                let isLower = scalar.value >= 0x61 && scalar.value <= 0x7A
                let isUpper = scalar.value >= 0x41 && scalar.value <= 0x5A
                let isHyphen = scalar.value == 0x2D
                guard isDigit || isLower || isUpper || isHyphen else {
                    return false
                }
                if !isDigit {
                    labelAllDigits = false
                }
            }
            if !labelAllDigits {
                allNumericLabels = false
            }
        }
        // Reject IPv4 literals (e.g. 127.0.0.1) and all-numeric TLDs.
        return !allNumericLabels
    }

    /// Validates that `origin` is a valid WebAuthn origin (`https://` or `http(s)://localhost`)
    /// whose host matches `rpId` by exact host or registrable domain suffix.
    static func validate(origin rawOrigin: String, matchesRpId rawRpId: String) -> Bool {
        let origin = rawOrigin.trimmingCharacters(in: .whitespacesAndNewlines)
        let rpId = canonicalizeRpId(rawRpId)
        guard !origin.isEmpty, !origin.hasSuffix(":"), isValidDomain(rpId) else { return false }

        for scalar in origin.unicodeScalars where scalar.value <= 0x20 || scalar.value == 0x7F {
            return false
        }

        guard let components = URLComponents(string: origin),
              let scheme = components.scheme?.lowercased(),
              let rawHost = components.host, !rawHost.isEmpty else {
            return false
        }

        guard components.user == nil,
              components.password == nil,
              components.path.isEmpty,
              components.query == nil,
              components.fragment == nil else {
            return false
        }
        if let port = components.port, !(1...65535).contains(port) {
            return false
        }

        let host = rawHost.lowercased()
        guard isValidDomain(host) else { return false }

        let isLocalhost = host == "localhost" || host.hasSuffix(".localhost")
        switch scheme {
        case "https":
            break
        case "http":
            guard isLocalhost else { return false }
        default:
            return false
        }

        if multiLabelPublicSuffixes.contains(rpId) {
            return false
        }

        if host == rpId {
            return rpId.contains(".") || rpId == "localhost"
        }

        guard rpId.contains(".") || rpId == "localhost" else {
            return false
        }
        return host.hasSuffix("." + rpId)
    }
}

/// W3C WebAuthn §5.8.1.1 deterministic `CollectedClientData` JSON serializer preserving exact key order and origin.
enum CollectedClientData {
    static func serialize(
        type: String = "webauthn.get",
        challengeBase64URL: String,
        origin: String,
        crossOrigin: Bool = false
    ) -> Data {
        let json = "{\"type\":\"\(escapeJSON(type))\",\"challenge\":\"\(escapeJSON(challengeBase64URL))\",\"origin\":\"\(escapeJSON(origin))\",\"crossOrigin\":\(crossOrigin ? "true" : "false")}"
        return Data(json.utf8)
    }

    static func sha256Hash(of clientDataJSON: Data) -> Data {
        Data(SHA256.hash(data: clientDataJSON))
    }

    private static func escapeJSON(_ string: String) -> String {
        var out = ""
        out.reserveCapacity(string.count)
        for scalar in string.unicodeScalars {
            switch scalar.value {
            case 0x22: out.append("\\\"")
            case 0x5C: out.append("\\\\")
            case 0x08: out.append("\\b")
            case 0x0C: out.append("\\f")
            case 0x0A: out.append("\\n")
            case 0x0D: out.append("\\r")
            case 0x09: out.append("\\t")
            case 0x00..<0x20:
                out.append(String(format: "\\u%04x", scalar.value))
            default:
                out.unicodeScalars.append(scalar)
            }
        }
        return out
    }
}

/// Decoded subset of CTAP2 `authenticatorGetInfo` (0x04) sent in the caBLEv2 post-handshake message.
struct CTAP2AuthenticatorInfo: Equatable, Sendable {
    let versions: [String]
    let supportsUV: Bool
    let supportsClientPin: Bool

    init(versions: [String] = ["FIDO_2_0"], supportsUV: Bool = true, supportsClientPin: Bool = false) {
        self.versions = versions
        self.supportsUV = supportsUV
        self.supportsClientPin = supportsClientPin
    }

    static func decode(from cborBytes: Data) -> CTAP2AuthenticatorInfo {
        guard let value = try? CableCBOR.decode(cborBytes), value.mapEntries != nil else {
            return CTAP2AuthenticatorInfo()
        }
        let versions = value[1]?.arrayValue?.compactMap(\.textValue) ?? ["FIDO_2_0"]
        let options = value[4]
        // Hybrid phone authenticators support built-in UV (Face ID / Touch ID) unless explicitly false.
        let uv = options?["uv"]?.boolValue ?? true
        let clientPin = options?["clientPin"]?.boolValue ?? false
        return CTAP2AuthenticatorInfo(versions: versions, supportsUV: uv, supportsClientPin: clientPin)
    }
}

enum CableCTAP2Error: LocalizedError, Equatable, Sendable {
    case invalidRequestDetails(String)
    case emptyResponse
    case authenticatorError(statusCode: UInt8)
    case malformedResponse(String)

    var errorDescription: String? {
        switch self {
        case .invalidRequestDetails(let detail):
            return detail
        case .emptyResponse:
            return "The iPhone returned an empty CTAP2 response."
        case .authenticatorError(let code):
            return Self.description(forStatusCode: code)
        case .malformedResponse(let detail):
            return "Could not read passkey response: \(detail)"
        }
    }

    /// Standard WebAuthn DOMException name to report to `chrome.webAuthenticationProxy.completeGetRequest`.
    var webAuthnErrorName: String {
        switch self {
        case .invalidRequestDetails:
            return "InvalidStateError"
        case .authenticatorError(let code):
            switch code {
            case 0x2E: return "NotAllowedError" // CTAP2_ERR_NO_CREDENTIALS
            case 0x27: return "NotAllowedError" // CTAP2_ERR_OPERATION_DENIED
            case 0x2D: return "AbortError"      // CTAP2_ERR_KEEPALIVE_CANCEL
            case 0x3A: return "NotAllowedError" // CTAP2_ERR_USER_ACTION_TIMEOUT
            case 0x19: return "InvalidStateError" // CTAP2_ERR_CREDENTIAL_EXCLUDED
            case 0x01: return "NotSupportedError" // CTAP1_ERR_INVALID_COMMAND
            default: return "NotAllowedError"
            }
        case .emptyResponse, .malformedResponse:
            return "UnknownError"
        }
    }

    static func description(forStatusCode code: UInt8) -> String {
        switch code {
        case 0x2E: return "No matching passkey was found on your iPhone for this site."
        case 0x27: return "Sign-in was cancelled or denied on your iPhone."
        case 0x2D: return "Sign-in was cancelled on your iPhone."
        case 0x3A: return "Timed out waiting for Face ID / Touch ID confirmation on your iPhone."
        case 0x31: return "User verification failed on your iPhone."
        case 0x3C: return "Your iPhone requires user verification that isn’t configured."
        default: return String(format: "Passkey authentication failed (CTAP2 status 0x%02X).", code)
        }
    }
}

/// CTAP2 `authenticatorGetAssertion` (command `0x02`) CBOR encoder and W3C JSON converter.
enum CTAP2GetAssertion {
    static let commandByte: UInt8 = 0x02
    static let statusOK: UInt8 = 0x00

    struct AssertionResult: Equatable, Sendable {
        let credentialId: Data
        let authenticatorData: Data
        let signature: Data
        let userHandle: Data?
        let numberOfCredentials: Int?
    }

    static func encodeRequest(
        rpId: String,
        clientDataHash: Data,
        allowCredentials: [WebAuthnGetRequestOptions.CredentialDescriptor],
        userVerification: String,
        authenticatorSupportsUV: Bool = true
    ) -> Data {
        precondition(clientDataHash.count == 32)
        var entries: [(CableCBORValue, CableCBORValue)] = [
            (.int(1), .text(rpId)),
            (.int(2), .bytes(clientDataHash))
        ]

        if !allowCredentials.isEmpty {
            let allowList: [CableCBORValue] = allowCredentials.map { cred in
                .map([
                    (.text("id"), .bytes(cred.rawId)),
                    (.text("type"), .text(cred.type))
                ])
            }
            entries.append((.int(3), .array(allowList)))
        }

        // Per CTAP 2.0/2.2 §6.2: "up" defaults to true (only included if false);
        // set "uv": true when requested ("required", or "preferred" if authenticator supports UV).
        var options: [(CableCBORValue, CableCBORValue)] = []
        let requestUV = userVerification == "required" || (userVerification == "preferred" && authenticatorSupportsUV)
        if requestUV {
            options.append((.text("uv"), .bool(true)))
        }
        if !options.isEmpty {
            entries.append((.int(5), .map(options)))
        }

        var payload = Data([commandByte])
        payload.append(CableCBOR.encode(.map(entries)))
        return payload
    }

    static func decodeResponse(
        _ data: Data,
        allowCredentials: [WebAuthnGetRequestOptions.CredentialDescriptor]
    ) throws -> AssertionResult {
        guard let status = data.first else {
            throw CableCTAP2Error.emptyResponse
        }
        guard status == statusOK else {
            throw CableCTAP2Error.authenticatorError(statusCode: status)
        }

        let body = Data(data.dropFirst())
        let decoded: CableCBORValue
        do {
            decoded = try CableCBOR.decode(body)
        } catch {
            throw CableCTAP2Error.malformedResponse("Invalid CBOR payload (\(error)).")
        }
        guard decoded.mapEntries != nil else {
            throw CableCTAP2Error.malformedResponse("Response body is not a CBOR map.")
        }

        guard let authData = decoded[2]?.bytesValue, authData.count >= 37 else {
            throw CableCTAP2Error.malformedResponse("Missing or truncated authData.")
        }
        guard let signature = decoded[3]?.bytesValue, !signature.isEmpty else {
            throw CableCTAP2Error.malformedResponse("Missing assertion signature.")
        }

        let credentialId: Data
        if let credId = decoded[1]?["id"]?.bytesValue, !credId.isEmpty {
            credentialId = credId
        } else if allowCredentials.count == 1 {
            // CTAP2 §6.2: credential (0x01) is optional when allowList has a single entry.
            credentialId = allowCredentials[0].rawId
        } else {
            throw CableCTAP2Error.malformedResponse("Missing credential ID.")
        }

        let userHandle = decoded[4]?["id"]?.bytesValue
        let numberOfCredentials = decoded[5]?.intValue.map { Int($0) }

        return AssertionResult(
            credentialId: credentialId,
            authenticatorData: authData,
            signature: signature,
            userHandle: userHandle,
            numberOfCredentials: numberOfCredentials
        )
    }

    /// Formats a CTAP2 assertion into the exact W3C `PublicKeyCredential` JSON expected by
    /// `chrome.webAuthenticationProxy.completeGetRequest` (`components/webauthn/json/value_conversions.cc`).
    static func makePublicKeyCredentialJSON(
        assertion: AssertionResult,
        clientDataJSON: Data
    ) throws -> String {
        let credIdEncoded = CableBase64URL.encode(assertion.credentialId)
        var responseDict: [String: Any] = [
            "clientDataJSON": CableBase64URL.encode(clientDataJSON),
            "authenticatorData": CableBase64URL.encode(assertion.authenticatorData),
            "signature": CableBase64URL.encode(assertion.signature)
        ]
        if let userHandle = assertion.userHandle {
            responseDict["userHandle"] = CableBase64URL.encode(userHandle)
        }

        let credentialDict: [String: Any] = [
            "id": credIdEncoded,
            "rawId": credIdEncoded,
            "type": "public-key",
            "authenticatorAttachment": "cross-platform",
            "clientExtensionResults": [String: Any](),
            "response": responseDict
        ]

        let jsonData = try JSONSerialization.data(withJSONObject: credentialDict, options: [.sortedKeys])
        guard let jsonString = String(data: jsonData, encoding: .utf8) else {
            throw CableCTAP2Error.malformedResponse("Failed to encode credential JSON as UTF-8.")
        }
        return jsonString
    }
}
