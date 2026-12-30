@preconcurrency import AVFoundation
import CoreMedia
import Foundation
import os
import SwiftUI
import SwarmHubCore
import Testing
@testable import SwarmHub

private let iosBotID = "2ffd6e56-0000-4000-8000-00000000abcd"
private let iosBotPath = "/api/browser-boxes/\(iosBotID)"
private let h264Ticket = "/desktop/session/" + String(repeating: "h264_", count: 8) + "xyz"
private let vncTicket = "/desktop/session/" + String(repeating: "vnc9-", count: 8) + "abc"

private let testSPS = Data([0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x19, 0x64])
private let testPPS = Data([0x68, 0xCE, 0x38, 0x80])
private let testIDR = Data([0x65, 0x88, 0x84, 0x00, 0x33, 0xFF])

private func makeAnnexBKeyframe() -> Data {
    var out = Data()
    for nalu in [testSPS, testPPS, testIDR] {
        out.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
        out.append(nalu)
    }
    return out
}

// MARK: - Isolated URLProtocol Mock

private final class BrowserBoxMockURLProtocol: URLProtocol, @unchecked Sendable {
    typealias Handler = @Sendable (URLRequest) -> (Int, Data)
    private static let lock = NSLock()
    private nonisolated(unsafe) static var handlers: [String: Handler] = [:]
    private nonisolated(unsafe) static var recordedRequests: [String: [URLRequest]] = [:]

    static func makeAPI(handler: @escaping Handler) -> (WorkspaceAPI, String) {
        let host = "box-\(UUID().uuidString.lowercased()).test"
        lock.withLock {
            handlers[host] = handler
            recordedRequests[host] = []
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [BrowserBoxMockURLProtocol.self]
        let session = URLSession(configuration: config)
        let api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: "tok", session: session)
        return (api, host)
    }

    static func recorded(_ host: String) -> [URLRequest] {
        lock.withLock { recordedRequests[host] ?? [] }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        var copy = request
        if copy.httpBody == nil, let stream = copy.httpBodyStream {
            stream.open()
            var data = Data()
            var buf = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let n = stream.read(&buf, maxLength: buf.count)
                if n <= 0 { break }
                data.append(buf, count: n)
            }
            stream.close()
            copy.httpBody = data
        }
        let handler = Self.lock.withLock { () -> Handler? in
            Self.recordedRequests[host, default: []].append(copy)
            return Self.handlers[host]
        }
        guard let handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotFindHost))
            return
        }
        let (status, data) = handler(copy)
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

private func jsonData(_ object: Any) -> Data {
    (try? JSONSerialization.data(withJSONObject: object)) ?? Data("{}".utf8)
}

private func requestBodyJSON(_ request: URLRequest) -> [String: Any] {
    guard let data = request.httpBody,
          let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
        return [:]
    }
    return obj
}

// MARK: - Mock H.264 Socket

private final class IOSMockH264Socket: BrowserBoxH264Socket, @unchecked Sendable {
    private struct State: @unchecked Sendable {
        var httpStatusCode: Int?
        var cancelled = false
        var sentFrames: [Data] = []
        var buffer: [Result<URLSessionWebSocketTask.Message, Error>] = []
        var waiters: [CheckedContinuation<URLSessionWebSocketTask.Message, Error>] = []
        var closed = false
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    var httpStatusCode: Int? {
        get { lock.withLock { $0.httpStatusCode } }
        set { lock.withLock { $0.httpStatusCode = newValue } }
    }
    var cancelled: Bool { lock.withLock { $0.cancelled } }
    var sentFrames: [Data] { lock.withLock { $0.sentFrames } }

    init(httpStatusCode: Int? = nil) {
        self.lock.withLock { $0.httpStatusCode = httpStatusCode }
    }

    func push(_ message: BrowserBoxH264Wire.ServerMessage) {
        enqueue(.success(.data(BrowserBoxH264Wire.encode(message))))
    }

    func fail(_ error: Error) {
        enqueue(.failure(error))
    }

    func finish() {
        let pending = lock.withLock { state -> [CheckedContinuation<URLSessionWebSocketTask.Message, Error>] in
            state.closed = true
            let waiters = state.waiters
            state.waiters.removeAll()
            return waiters
        }
        for waiter in pending {
            waiter.resume(throwing: URLError(.networkConnectionLost))
        }
    }

    func resume() {}

    func receive() async throws -> URLSessionWebSocketTask.Message {
        try await withCheckedThrowingContinuation { continuation in
            let immediate: Result<URLSessionWebSocketTask.Message, Error>? = lock.withLock { state in
                if !state.buffer.isEmpty {
                    return state.buffer.removeFirst()
                }
                if state.closed {
                    return .failure(URLError(.networkConnectionLost))
                }
                state.waiters.append(continuation)
                return nil
            }
            if let immediate {
                continuation.resume(with: immediate)
            }
        }
    }

    func send(_ data: Data) async throws {
        lock.withLock { $0.sentFrames.append(data) }
    }

    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        let pending = lock.withLock { state -> [CheckedContinuation<URLSessionWebSocketTask.Message, Error>] in
            state.cancelled = true
            state.closed = true
            let waiters = state.waiters
            state.waiters.removeAll()
            return waiters
        }
        for waiter in pending {
            waiter.resume(throwing: URLError(.networkConnectionLost))
        }
    }

    private func enqueue(_ result: Result<URLSessionWebSocketTask.Message, Error>) {
        let waiter: CheckedContinuation<URLSessionWebSocketTask.Message, Error>? = lock.withLock { state in
            if !state.waiters.isEmpty {
                return state.waiters.removeFirst()
            }
            state.buffer.append(result)
            return nil
        }
        waiter?.resume(with: result)
    }
}

private func waitUntil(_ condition: @MainActor () -> Bool, timeoutMs: Int = 1500) async {
    let deadline = ContinuousClock.now.advanced(by: .milliseconds(timeoutMs))
    while ContinuousClock.now < deadline {
        if await condition() { return }
        try? await Task.sleep(for: .milliseconds(10))
    }
}

// MARK: - Tests

@MainActor
struct MobileBrowserBoxTests {
    @Test func pollAutoOpensWatchAndTransitionsWatchTakeOverHandBack() async {
        let boxState = OSAllocatedUnfairLock(initialState: "stopped")
        let (api, host) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                let s = boxState.withLock { $0 }
                return (200, jsonData(["state": s, "can_resume": s == "running", "streams": ["vnc", "h264"]]))
            case ("POST", iosBotPath):
                return (200, jsonData(["path": h264Ticket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            case ("GET", "/api/browser-box/chrome"):
                return (200, jsonData(["mode": "box"]))
            default:
                return (404, Data())
            }
        }

        let sockets = OSAllocatedUnfairLock(initialState: [IOSMockH264Socket]())
        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        model.makeH264Client = {
            let client = BrowserBoxH264Client()
            client.makeSocket = { _ in
                let ws = IOSMockH264Socket()
                sockets.withLock { $0.append(ws) }
                return ws
            }
            return client
        }

        // Initial poll while stopped -> stays idle
        await model.poll()
        #expect(model.state == .stopped)
        #expect(model.link == .idle)

        // Box becomes running -> poll auto-opens Watch on H.264
        boxState.withLock { $0 = "running" }
        await model.poll()
        #expect(model.transport == .h264)
        #expect(model.link == .opening(control: false))

        let watchSocket = sockets.withLock { $0.last }!
        watchSocket.push(.meta(.init(width: 1280, height: 800, fps: 30, codec: "h264", control: false)))
        watchSocket.push(.videoAU(.init(ptsMicros: 1000, flags: 1, width: 1280, height: 800, annexB: makeAnnexBKeyframe())))
        await waitUntil { model.link == .watching }
        #expect(model.link == .watching)

        // Take Over
        await model.open(control: true)
        #expect(model.link == .opening(control: true))
        let controlSocket = sockets.withLock { $0.last }!
        #expect(controlSocket !== watchSocket)
        controlSocket.push(.meta(.init(width: 1280, height: 800, fps: 30, codec: "h264", control: true)))
        controlSocket.push(.videoAU(.init(ptsMicros: 2000, flags: 1, width: 1280, height: 800, annexB: makeAnnexBKeyframe())))
        await waitUntil { model.link == .controlling }
        #expect(model.link == .controlling)

        // Hand Back -> closes control socket & opens Watch
        await model.handBack()
        #expect(controlSocket.cancelled)
        let resumedWatchSocket = sockets.withLock { $0.last }!
        #expect(resumedWatchSocket !== controlSocket)
        resumedWatchSocket.push(.meta(.init(width: 1280, height: 800, fps: 30, codec: "h264", control: false)))
        resumedWatchSocket.push(.videoAU(.init(ptsMicros: 3000, flags: 1, width: 1280, height: 800, annexB: makeAnnexBKeyframe())))
        await waitUntil { model.link == .watching }
        #expect(model.link == .watching)

        let ticketPosts = BrowserBoxMockURLProtocol.recorded(host).filter { $0.httpMethod == "POST" && $0.url?.path == iosBotPath }
        #expect(ticketPosts.count == 3)
        #expect(requestBodyJSON(ticketPosts[0])["control"] as? Bool == false)
        #expect(requestBodyJSON(ticketPosts[1])["control"] as? Bool == true)
        #expect(requestBodyJSON(ticketPosts[2])["control"] as? Bool == false)
    }

    @Test func conflict409SurfacesConflictWithoutVNCFallbackLoop() async {
        let (api, host) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                return (200, jsonData(["state": "running", "can_resume": true, "streams": ["vnc", "h264"]]))
            case ("POST", iosBotPath):
                return (200, jsonData(["path": h264Ticket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            default:
                return (404, Data())
            }
        }

        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        var vncConnectCount = 0
        model.onVNCConnect = { _ in vncConnectCount += 1 }
        model.makeH264Client = {
            let client = BrowserBoxH264Client()
            // The poll's watch connects quietly; only the take-over meets another controller.
            let opened = OSAllocatedUnfairLock(initialState: 0)
            client.makeSocket = { _ in
                let first = opened.withLock { count -> Bool in
                    count += 1
                    return count == 1
                }
                if first { return IOSMockH264Socket() }
                let ws = IOSMockH264Socket(httpStatusCode: 409)
                ws.fail(URLError(.badServerResponse))
                return ws
            }
            return client
        }

        await model.poll()
        await model.open(control: true)
        await waitUntil {
            if case .conflict = model.link { return true }
            return false
        }

        #expect(model.link == .conflict(BrowserBoxH264Client.conflictMessage))
        #expect(model.h264FallbackTriggered == false)
        #expect(vncConnectCount == 0)
        // Only the watch + control tickets were issued; no extra VNC fallback ticket
        let posts = BrowserBoxMockURLProtocol.recorded(host).filter { $0.httpMethod == "POST" && $0.url?.path == iosBotPath }
        #expect(posts.count <= 2)
    }

    @Test func h264FirstFrameTimeoutFallsBackToVNC() async {
        let (api, host) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                return (200, jsonData(["state": "running", "can_resume": true, "streams": ["vnc", "h264"]]))
            case ("POST", iosBotPath):
                let body = requestBodyJSON(req)
                let proto = body["protocol"] as? String
                return (200, jsonData(["path": proto == "h264" ? h264Ticket : vncTicket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            default:
                return (404, Data())
            }
        }

        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        var vncConnected: MobileBrowserBoxModel.VNCConnection?
        model.onVNCConnect = { vncConnected = $0 }
        model.makeH264Client = {
            let client = BrowserBoxH264Client()
            client.firstFrameTimeout = .milliseconds(60)
            client.makeSocket = { _ in IOSMockH264Socket() } // never sends a frame
            return client
        }

        await model.poll()
        await waitUntil { model.transport == .vnc && vncConnected != nil }

        #expect(model.h264FallbackTriggered == true)
        // Only for a while: one slow start must not keep this screen on VNC.
        #expect(!model.h264Fallback.isActive(at: .now.addingTimeInterval(BrowserBoxH264Fallback.firstPause + 1)))
        #expect(model.transport == .vnc)
        #expect(vncConnected?.path == vncTicket)
        #expect(vncConnected?.control == false)

        // Simulate noVNC connect event
        if let attempt = vncConnected?.attemptID {
            model.handleVNCEvent(["event": "connect", "control": false, "attempt": attempt])
        }
        #expect(model.link == .watching)

        let posts = BrowserBoxMockURLProtocol.recorded(host).filter { $0.httpMethod == "POST" && $0.url?.path == iosBotPath }
        #expect(posts.count == 2)
        #expect(requestBodyJSON(posts[0])["protocol"] as? String == "h264")
        #expect(requestBodyJSON(posts[1])["protocol"] == nil)
    }

    @Test func vncScreenThatGoesQuietEndsInsteadOfConnectingForever() async {
        let (api, _) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                return (200, jsonData(["state": "running", "can_resume": true, "streams": ["vnc"]]))
            case ("POST", iosBotPath):
                return (200, jsonData(["path": vncTicket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            default:
                return (404, Data())
            }
        }

        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        model.vncOpenTimeout = .milliseconds(60)
        var disconnects = 0
        model.onVNCDisconnect = { disconnects += 1 }
        await model.poll()
        await waitUntil {
            if case .ended = model.link { return true }
            return false
        }
        // `.ended` is what the next poll opens again; the quiet socket is closed.
        #expect(model.link == .ended("The screen did not answer in time."))
        #expect(model.pendingVNCConnection == nil)
        #expect(disconnects >= 2)
    }

    @Test func botTakeBackNoteSurfacesAndResumesWatching() async {
        let noteBox = OSAllocatedUnfairLock<String?>(initialState: nil)
        let (api, _) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                var payload: [String: Any] = ["state": "running", "can_resume": true, "streams": ["vnc", "h264"]]
                if let n = noteBox.withLock({ $0 }) { payload["note"] = n }
                return (200, jsonData(payload))
            case ("POST", iosBotPath):
                return (200, jsonData(["path": h264Ticket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            default:
                return (404, Data())
            }
        }

        let sockets = OSAllocatedUnfairLock(initialState: [IOSMockH264Socket]())
        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        model.makeH264Client = {
            let client = BrowserBoxH264Client()
            client.makeSocket = { _ in
                let ws = IOSMockH264Socket()
                sockets.withLock { $0.append(ws) }
                return ws
            }
            return client
        }

        await model.poll()
        await model.open(control: true)
        let controlSocket = sockets.withLock { $0.last }!
        controlSocket.push(.meta(.init(width: 1280, height: 800, fps: 30, codec: "h264", control: true)))
        controlSocket.push(.videoAU(.init(ptsMicros: 1000, flags: 1, width: 1280, height: 800, annexB: makeAnnexBKeyframe())))
        await waitUntil { model.link == .controlling }

        // Bot takes control back: control socket closes and next poll carries `note`.
        noteBox.withLock { $0 = "Jarvis took the browser back." }
        controlSocket.finish()
        await waitUntil {
            if case .ended = model.link { return true }
            return false
        }

        await model.poll()
        #expect(model.note == "Jarvis took the browser back.")
        #expect(model.link == .opening(control: false))
    }

    @Test func scenePhaseBackgroundDisconnectsAndForegroundResumesAsWatching() async {
        let (api, host) = BrowserBoxMockURLProtocol.makeAPI { req in
            switch (req.httpMethod, req.url?.path) {
            case ("GET", iosBotPath):
                return (200, jsonData(["state": "running", "can_resume": true, "streams": ["vnc", "h264"]]))
            case ("POST", iosBotPath):
                return (200, jsonData(["path": h264Ticket]))
            case ("GET", "/api/browser-box"):
                return (200, jsonData(["enabled": true, "bot": iosBotID]))
            default:
                return (404, Data())
            }
        }

        let sockets = OSAllocatedUnfairLock(initialState: [IOSMockH264Socket]())
        let model = MobileBrowserBoxModel(botID: iosBotID, botName: "Jarvis", api: api)
        model.makeH264Client = {
            let client = BrowserBoxH264Client()
            client.makeSocket = { _ in
                let ws = IOSMockH264Socket()
                sockets.withLock { $0.append(ws) }
                return ws
            }
            return client
        }

        await model.poll()
        await model.open(control: true)
        let controlSocket = sockets.withLock { $0.last }!
        controlSocket.push(.meta(.init(width: 1280, height: 800, fps: 30, codec: "h264", control: true)))
        controlSocket.push(.videoAU(.init(ptsMicros: 1000, flags: 1, width: 1280, height: 800, annexB: makeAnnexBKeyframe())))
        await waitUntil { model.link == .controlling }

        // Backgrounding while controlling must disconnect and NOT re-take control on foreground.
        model.handleScenePhase(.background)
        #expect(model.link == .idle)
        #expect(controlSocket.cancelled)
        #expect(model.resumeWatchingOnForeground == true)

        // The box says "opening" before its request leaves, so wait for the request itself.
        func ticketRequests() -> [URLRequest] {
            BrowserBoxMockURLProtocol.recorded(host).filter { $0.httpMethod == "POST" && $0.url?.path == iosBotPath }
        }
        let before = ticketRequests().count
        model.handleScenePhase(.active)
        await waitUntil { ticketRequests().count > before }

        #expect(model.link == .opening(control: false))
        // The poll watched, the person took over, and the foreground only watches again.
        #expect(ticketRequests().map { requestBodyJSON($0)["control"] as? Bool } == [false, true, false])
    }
}
