import Foundation
#if canImport(Darwin)
import Darwin
#elseif canImport(Glibc)
import Glibc
#endif

public struct GoogleOAuthCallbackPayload: Equatable, Sendable {
    public let state: OAuthSecretToken
    public let code: OAuthSecretToken?
    public let error: String?

    public init(state: OAuthSecretToken, code: OAuthSecretToken?, error: String?) {
        self.state = state
        self.code = code
        self.error = error
    }
}

public enum GoogleOAuthListenerError: Error, Equatable, Sendable {
    case bindFailed
    case alreadyConsumed
    case cancelled
    case timedOut
}

/// Ephemeral loopback-only HTTP listener bound strictly to `127.0.0.1` on an OS-assigned port.
/// Accepts exactly one `GET /api/integrations/google/oauth/callback` request matching the expected
/// OAuth `state`, then immediately closes the listening socket. Never logs codes, states, or tokens.
public final class GoogleOAuthLoopbackListener: @unchecked Sendable {
    public static let callbackPath = GoogleOAuthValidator.callbackPath

    public let port: UInt16
    private let completionRedirectURL: String?
    private let lock = NSLock()
    private var listenFD: Int32
    private var stopped = false
    private var consumed = false
    /// While the accept loop runs it alone closes the socket, so its number is never reused under it.
    private var accepting = false

    public init(completionRedirectURL: String? = "swarmhub://oauth-complete") throws {
        self.completionRedirectURL = completionRedirectURL
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw GoogleOAuthListenerError.bindFailed
        }
        #if canImport(Darwin)
        var noSigPipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
        #endif

        var addr = sockaddr_in()
        #if canImport(Darwin)
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        #endif
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = in_port_t(0).bigEndian
        addr.sin_addr = in_addr(s_addr: UInt32(INADDR_LOOPBACK).bigEndian)

        let bindResult = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                bind(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bindResult == 0 else {
            close(fd)
            throw GoogleOAuthListenerError.bindFailed
        }

        guard listen(fd, 8) == 0 else {
            close(fd)
            throw GoogleOAuthListenerError.bindFailed
        }

        var boundAddr = sockaddr_in()
        var boundLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameResult = withUnsafeMutablePointer(to: &boundAddr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                getsockname(fd, sockPtr, &boundLen)
            }
        }
        guard nameResult == 0 else {
            close(fd)
            throw GoogleOAuthListenerError.bindFailed
        }
        let assignedPort = UInt16(bigEndian: boundAddr.sin_port)
        guard assignedPort > 0 else {
            close(fd)
            throw GoogleOAuthListenerError.bindFailed
        }

        self.listenFD = fd
        self.port = assignedPort
    }

    deinit {
        stop()
    }

    public func stop() {
        let fd: Int32 = lock.withLock {
            stopped = true
            guard !accepting else { return -1 }
            defer { listenFD = -1 }
            return listenFD
        }
        if fd >= 0 { close(fd) }
    }

    private func finishAccepting() {
        lock.withLock { accepting = false }
        stop()
    }

    public func waitForCallback(
        expectedState: OAuthSecretToken,
        timeout: Duration = .seconds(300)
    ) async throws -> GoogleOAuthCallbackPayload {
        guard !expectedState.isEmpty else {
            stop()
            throw GoogleOAuthListenerError.cancelled
        }
        let refusal: GoogleOAuthListenerError? = lock.withLock {
            if consumed || accepting { return .alreadyConsumed }
            if stopped { return .cancelled }
            accepting = true
            return nil
        }
        if let refusal { throw refusal }

        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    let result = self.acceptLoop(expectedState: expectedState, timeout: timeout)
                    self.finishAccepting()
                    continuation.resume(with: result)
                }
            }
        } onCancel: {
            self.stop()
        }
    }

    private func acceptLoop(
        expectedState: OAuthSecretToken,
        timeout: Duration
    ) -> Result<GoogleOAuthCallbackPayload, Error> {
        let deadline = ContinuousClock.now + timeout

        while true {
            let (fd, isStopped, isConsumed) = lock.withLock { (listenFD, stopped, consumed) }
            if isConsumed {
                return .failure(GoogleOAuthListenerError.alreadyConsumed)
            }
            if isStopped || fd < 0 {
                return .failure(GoogleOAuthListenerError.cancelled)
            }
            if ContinuousClock.now >= deadline {
                return .failure(GoogleOAuthListenerError.timedOut)
            }

            let remaining = deadline - ContinuousClock.now
            let remainingMs = max(
                1,
                min(
                    50,
                    Int32(remaining.components.seconds * 1000 + remaining.components.attoseconds / 1_000_000_000_000_000)
                )
            )

            var pfd = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            let ready = poll(&pfd, 1, remainingMs)
            if ready == 0 {
                continue
            }
            if ready < 0 {
                if errno == EINTR { continue }
                let wasStopped = lock.withLock { stopped }
                return .failure(wasStopped ? GoogleOAuthListenerError.cancelled : GoogleOAuthListenerError.bindFailed)
            }
            if (pfd.revents & Int16(POLLNVAL | POLLERR | POLLHUP)) != 0 {
                return .failure(GoogleOAuthListenerError.cancelled)
            }

            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFD = withUnsafeMutablePointer(to: &clientAddr) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    accept(fd, sockPtr, &clientLen)
                }
            }
            if clientFD < 0 {
                if errno == EINTR || errno == EAGAIN { continue }
                let wasStopped = lock.withLock { stopped }
                return .failure(wasStopped ? GoogleOAuthListenerError.cancelled : GoogleOAuthListenerError.bindFailed)
            }

            if let payload = handleConnection(clientFD, expectedState: expectedState, deadline: deadline) {
                return .success(payload)
            }
        }
    }

    private func handleConnection(
        _ clientFD: Int32,
        expectedState: OAuthSecretToken,
        deadline: ContinuousClock.Instant
    ) -> GoogleOAuthCallbackPayload? {
        defer { close(clientFD) }

        #if canImport(Darwin)
        var noSigPipe: Int32 = 1
        setsockopt(clientFD, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
        #endif
        var tv = timeval(tv_sec: 2, tv_usec: 0)
        setsockopt(clientFD, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(clientFD, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        guard let requestData = readHTTPHeaders(
            clientFD, maxBytes: 8192, deadline: min(deadline, ContinuousClock.now + .seconds(3))
        ),
              let requestText = String(data: requestData, encoding: .utf8),
              let firstLine = requestText.components(separatedBy: "\r\n").first
        else {
            writeResponse(clientFD, status: "400 Bad Request", body: "Invalid request.")
            return nil
        }

        let parts = firstLine.split(separator: " ", omittingEmptySubsequences: false)
        guard parts.count == 3 else {
            writeResponse(clientFD, status: "400 Bad Request", body: "Invalid request.")
            return nil
        }
        let method = String(parts[0])
        let target = String(parts[1])

        guard method == "GET" else {
            writeResponse(clientFD, status: "405 Method Not Allowed", body: "Method not allowed.")
            return nil
        }

        // Reject cross-origin fetch/XHR requests carrying an Origin header.
        let headerLines = requestText.components(separatedBy: "\r\n").dropFirst()
        for line in headerLines where !line.isEmpty {
            if let colon = line.firstIndex(of: ":") {
                let name = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
                if name == "origin" {
                    writeResponse(clientFD, status: "403 Forbidden", body: "Forbidden.")
                    return nil
                }
            }
        }

        guard let components = URLComponents(string: "http://127.0.0.1\(target)"),
              components.path == Self.callbackPath
        else {
            writeResponse(clientFD, status: "404 Not Found", body: "Not found.")
            return nil
        }

        var params: [String: String] = [:]
        for item in components.queryItems ?? [] {
            guard let value = item.value, params.updateValue(value, forKey: item.name) == nil else {
                writeResponse(clientFD, status: "400 Bad Request", body: "Duplicate parameter.")
                return nil
            }
        }

        guard let rawState = params["state"], !rawState.isEmpty else {
            writeResponse(clientFD, status: "400 Bad Request", body: "Missing sign-in state.")
            return nil
        }
        let incomingState = OAuthSecretToken(rawState)
        guard incomingState.constantTimeEquals(expectedState) else {
            writeResponse(clientFD, status: "400 Bad Request", body: "Sign-in state did not match.")
            return nil
        }

        let won: Bool = lock.withLock {
            if consumed || stopped { return false }
            consumed = true
            return true
        }
        guard won else {
            writeResponse(clientFD, status: "409 Conflict", body: "Sign-in already completed.")
            return nil
        }

        let code = params["code"].flatMap { $0.isEmpty ? nil : OAuthSecretToken($0) }
        let error = params["error"].flatMap { raw -> String? in
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }

        if let redirectURL = completionRedirectURL, !redirectURL.isEmpty {
            writeRedirectResponse(clientFD, location: redirectURL)
        } else {
            writeResponse(
                clientFD,
                status: "200 OK",
                contentType: "text/html; charset=utf-8",
                body: "<!doctype html><html><body style=\"font-family:-apple-system,sans-serif;padding:24px;\"><p>Returning to SwarmHub…</p></body></html>"
            )
        }

        return GoogleOAuthCallbackPayload(state: incomingState, code: code, error: error)
    }

    private func readHTTPHeaders(_ fd: Int32, maxBytes: Int, deadline: ContinuousClock.Instant) -> Data? {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 1024)
        let terminator = Data("\r\n\r\n".utf8)
        while buffer.count < maxBytes, ContinuousClock.now < deadline, !lock.withLock({ stopped }) {
            let n = recv(fd, &chunk, chunk.count, 0)
            if n <= 0 { break }
            buffer.append(chunk, count: n)
            if buffer.range(of: terminator) != nil {
                return buffer
            }
        }
        return nil
    }

    private func writeResponse(
        _ fd: Int32,
        status: String,
        contentType: String = "text/plain; charset=utf-8",
        body: String
    ) {
        let bodyData = Data(body.utf8)
        let head = [
            "HTTP/1.1 \(status)",
            "Content-Type: \(contentType)",
            "Content-Length: \(bodyData.count)",
            "Cache-Control: no-store",
            "Referrer-Policy: no-referrer",
            "Connection: close",
            "",
            "",
        ].joined(separator: "\r\n")
        sendAll(fd, Data(head.utf8) + bodyData)
    }

    private func writeRedirectResponse(_ fd: Int32, location: String) {
        let body = "<!doctype html><html><body style=\"font-family:-apple-system,sans-serif;padding:24px;\"><p>Returning to SwarmHub…</p></body></html>"
        let bodyData = Data(body.utf8)
        let head = [
            "HTTP/1.1 302 Found",
            "Location: \(location)",
            "Content-Type: text/html; charset=utf-8",
            "Content-Length: \(bodyData.count)",
            "Cache-Control: no-store",
            "Referrer-Policy: no-referrer",
            "Connection: close",
            "",
            "",
        ].joined(separator: "\r\n")
        sendAll(fd, Data(head.utf8) + bodyData)
    }

    private func sendAll(_ fd: Int32, _ data: Data) {
        data.withUnsafeBytes { rawBuffer in
            guard let base = rawBuffer.baseAddress else { return }
            var sent = 0
            while sent < data.count {
                let n = send(fd, base.advanced(by: sent), data.count - sent, 0)
                if n <= 0 { break }
                sent += n
            }
        }
    }
}
