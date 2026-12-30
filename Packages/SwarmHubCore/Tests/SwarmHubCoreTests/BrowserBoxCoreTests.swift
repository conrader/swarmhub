import CoreGraphics
import CoreMedia
import Foundation
import os
import Testing
@testable import SwarmHubCore

private let testTicket = "/desktop/session/" + String(repeating: "aZ0_-", count: 8) + "abc"
private let validSPS = Data([0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x19, 0x64])
private let validPPS = Data([0x68, 0xCE, 0x38, 0x80])
private let validIDR = Data([0x65, 0x88, 0x84, 0x00, 0x33, 0xFF])
private let validPSlice = Data([0x41, 0x9A, 0x24, 0x6C, 0x41])

private func annexB4(_ nalus: [Data]) -> Data {
    var out = Data()
    for nalu in nalus {
        out.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
        out.append(nalu)
    }
    return out
}

private final class CoreMockTransport: SwarmHubHTTPTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var _endpoints: [SwarmHubEndpoint] = []
    private let handler: @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse

    var endpoints: [SwarmHubEndpoint] { lock.withLock { _endpoints } }

    init(handler: @escaping @Sendable (SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse) {
        self.handler = handler
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        lock.withLock { _endpoints.append(endpoint) }
        return try await handler(endpoint)
    }
}

private final class ConflictMockSocket: BrowserBoxH264Socket, @unchecked Sendable {
    let statusCode: Int?
    let receiveError: Error
    private let cancelledLock = OSAllocatedUnfairLock(initialState: false)

    var httpStatusCode: Int? { statusCode }
    var wasCancelled: Bool { cancelledLock.withLock { $0 } }

    init(statusCode: Int? = 409, receiveError: Error = URLError(.badServerResponse)) {
        self.statusCode = statusCode
        self.receiveError = receiveError
    }

    func resume() {}
    func receive() async throws -> URLSessionWebSocketTask.Message { throw receiveError }
    func send(_ data: Data) async throws {}
    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        cancelledLock.withLock { $0 = true }
    }
}

/// A socket whose messages the test sends, one by one.
private final class StreamMockSocket: BrowserBoxH264Socket, @unchecked Sendable {
    private let queue = OSAllocatedUnfairLock(initialState: [Data]())

    func push(_ message: BrowserBoxH264Wire.ServerMessage) {
        let data = BrowserBoxH264Wire.encode(message)
        queue.withLock { $0.append(data) }
    }

    func resume() {}
    func receive() async throws -> URLSessionWebSocketTask.Message {
        while true {
            let next = queue.withLock { state -> Data? in state.isEmpty ? nil : state.removeFirst() }
            if let next { return .data(next) }
            try await Task.sleep(for: .milliseconds(5))
        }
    }
    func send(_ data: Data) async throws {}
    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {}
}

struct BrowserBoxCoreTests {
    // MARK: - Status & WaitingForPerson Decoding

    @Test func browserBoxStatusDecodesSnakeCaseAndCamelCase() throws {
        let json = Data(#"{"state":"running","note":"Jarvis took the browser back.","can_resume":true,"streams":["vnc","h264"]}"#.utf8)
        let defaultDecoded = try SwarmHubWire.makeDecoder().decode(BrowserBoxStatus.self, from: json)
        let snakeDecoded = try SwarmHubWire.makeSnakeCaseDecoder().decode(BrowserBoxStatus.self, from: json)

        for status in [defaultDecoded, snakeDecoded] {
            #expect(status.state == .running)
            #expect(status.note == "Jarvis took the browser back.")
            #expect(status.canResume == true)
            #expect(status.supportsH264 == true)
            #expect(status.availableStreams == ["vnc", "h264"])
        }

        let legacy = try SwarmHubWire.makeDecoder().decode(BrowserBoxStatus.self, from: Data(#"{"state":"stopped"}"#.utf8))
        #expect(legacy.state == .stopped)
        #expect(legacy.canResume == false)
        #expect(legacy.supportsH264 == false)
        #expect(legacy.availableStreams == ["vnc"])
    }

    @Test func serverStatusDecodesWaitingForPerson() throws {
        let json = Data(#"{"enabled":true,"bot":"bot-1","waiting_for_person":{"since_ms":1000,"expires_at_ms":2000,"reason":"Complete 2FA","tab_index":1}}"#.utf8)
        let decoded = try SwarmHubWire.makeSnakeCaseDecoder().decode(BrowserBoxServerStatus.self, from: json)
        #expect(decoded.enabled == true)
        #expect(decoded.bot == "bot-1")
        #expect(decoded.waitingForPerson == BrowserBoxWaitingForPerson(sinceMs: 1000, expiresAtMs: 2000, reason: "Complete 2FA", tabIndex: 1))
    }

    // MARK: - URL, Ticket & Socket Headers

    @Test func socketRequestBuildsTailscaleAndLoopbackHeaders() throws {
        #expect(BrowserBoxURL.validTicketPath(testTicket))
        #expect(!BrowserBoxURL.validTicketPath("/desktop/session/too-short"))
        #expect(!BrowserBoxURL.validTicketPath("https://evil.test" + testTicket))

        let tsBase = try #require(URL(string: "https://mac.tail123.ts.net:8444"))
        let tsReq = try #require(BrowserBoxURL.socketRequest(path: testTicket, base: tsBase))
        #expect(tsReq.url?.absoluteString == "wss://mac.tail123.ts.net:8444" + testTicket)
        #expect(tsReq.value(forHTTPHeaderField: "Host") == "mac.tail123.ts.net:8444")
        #expect(tsReq.value(forHTTPHeaderField: "Origin") == "https://mac.tail123.ts.net:8444")

        let defaultPortBase = try #require(URL(string: "https://mac.tail123.ts.net:443"))
        let defaultPortReq = try #require(BrowserBoxURL.socketRequest(path: testTicket, base: defaultPortBase))
        #expect(defaultPortReq.value(forHTTPHeaderField: "Host") == "mac.tail123.ts.net")
        #expect(defaultPortReq.value(forHTTPHeaderField: "Origin") == "https://mac.tail123.ts.net")

        let loopbackBase = try #require(URL(string: "http://127.0.0.1:49152"))
        let loopbackReq = try #require(BrowserBoxURL.socketRequest(path: testTicket, base: loopbackBase))
        #expect(loopbackReq.url?.absoluteString == "ws://127.0.0.1:49152" + testTicket)
        #expect(loopbackReq.value(forHTTPHeaderField: "Host") == "127.0.0.1:49152")
        #expect(loopbackReq.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:49152")

        #expect(BrowserBoxURL.screenReachable(tsBase))
        #expect(BrowserBoxURL.screenReachable(loopbackBase))
        #expect(!BrowserBoxURL.screenReachable(try #require(URL(string: "http://remote.example:8787"))))
    }

    @Test func classicScriptTransformsNoVNCModule() {
        let valid = "const RFB = function() {};\nexport { RFB as default };\n"
        let script = BrowserBoxURL.classicScript(fromModule: valid)
        #expect(script?.contains("window.swarmRFB") == true)
        #expect(script?.contains("window.RFB = RFB;") == true)
        #expect(BrowserBoxURL.classicScript(fromModule: "import x from 'y';\nexport { RFB as default };") == nil)
    }

    // MARK: - Endpoints & API Client

    @Test func browserBoxEndpointsAndAPIClient() async throws {
        let transport = CoreMockTransport { endpoint in
            switch (endpoint.method, endpoint.path) {
            case (.get, "/api/browser-boxes/bot-1"):
                return SwarmHubHTTPResponse(data: Data(#"{"state":"running","can_resume":true,"streams":["vnc","h264"]}"#.utf8))
            case (.post, "/api/browser-boxes/bot-1"):
                return SwarmHubHTTPResponse(data: Data(#"{"path":"\#(testTicket)"}"#.utf8))
            case (.post, "/api/browser-boxes/bot-1/stop"):
                return SwarmHubHTTPResponse(data: Data(#"{"state":"stopped"}"#.utf8))
            case (.get, "/api/browser-box"):
                return SwarmHubHTTPResponse(data: Data(#"{"enabled":true,"bot":"bot-1","waiting_for_person":null}"#.utf8))
            default:
                Issue.record("Unexpected endpoint \(endpoint.method) \(endpoint.path)")
                return SwarmHubHTTPResponse(data: Data(), statusCode: 404)
            }
        }
        let client = SwarmHubAPIClient(transport: transport)

        let status = try await client.browserBoxStatus(botID: "bot-1")
        #expect(status.state == .running && status.supportsH264)

        let ticket = try await client.browserBoxTicket(botID: "bot-1", control: true, existingOnly: true, protocol: "h264")
        #expect(ticket.path == testTicket)

        let stopped = try await client.stopBrowserBox(botID: "bot-1")
        #expect(stopped.resolvedState == .stopped)

        let server = try await client.browserBoxServerStatus()
        #expect(server.enabled && server.bot == "bot-1")

        let calls = transport.endpoints
        #expect(calls.count == 4)
        // The box runs, so the bridge answers at once: a silent request must not hold the screen for minutes.
        #expect(calls[1].timeout == BrowserBoxURL.resumeSeconds)
        #expect(try SwarmHubEndpoint.browserBoxTicket(botID: "bot-1", control: false).timeout == 420)
        #expect(calls[2].timeout == 240)
        let ticketBody = try #require(calls[1].body.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any])
        #expect(ticketBody["control"] as? Bool == true)
        #expect(ticketBody["existing_only"] as? Bool == true)
        #expect(ticketBody["protocol"] as? String == "h264")
    }

    // MARK: - H.264 Wire, Annex-B Converter & 409 Conflict

    @Test func h264WireRoundTripAndSplitReassembly() throws {
        let meta = BrowserBoxH264Wire.StreamMeta(width: 1280, height: 800, fps: 30, codec: "h264", control: true)
        let au = BrowserBoxH264Wire.VideoAU(ptsMicros: 42_000, flags: 0x01, width: 1280, height: 800, annexB: Data([0, 0, 0, 1, 0x65]))
        let combined = BrowserBoxH264Wire.encode(.meta(meta))
            + BrowserBoxH264Wire.encode(.videoAU(au))
            + BrowserBoxH264Wire.encode(BrowserBoxH264Wire.ServerMessage.clipboard("hello"))
            + BrowserBoxH264Wire.encode(.pong(999))

        var decoder = BrowserBoxH264Wire.FrameDecoder()
        let half = combined.count / 2
        let part1 = try decoder.decodeServerMessages(Data(combined[..<half]))
        let part2 = try decoder.decodeServerMessages(Data(combined[half...]))
        #expect(part1 + part2 == [.meta(meta), .videoAU(au), .clipboard("hello"), .pong(999)])

        let ptrBytes = BrowserBoxH264Wire.encode(.pointer(x: 640, y: 400, buttonMask: BrowserBoxH264Wire.PointerButton.left))
        var rawDec = BrowserBoxH264Wire.FrameDecoder()
        let rawFrames = try rawDec.append(ptrBytes)
        #expect(rawFrames.count == 1)
        let decodedClient = try BrowserBoxH264Wire.decodeClient(type: rawFrames[0].type, payload: rawFrames[0].payload)
        #expect(decodedClient == .pointer(x: 640, y: 400, buttonMask: BrowserBoxH264Wire.PointerButton.left))
    }

    @Test func annexBConverterBuildsSampleBufferFromKeyframe() throws {
        let converter = H264AnnexBConverter()
        // P-slice before keyframe is dropped
        let dropped = try converter.convert(annexB: annexB4([validPSlice]), ptsMicros: 100, isKeyframe: false)
        #expect(dropped == nil)

        // SPS + PPS + IDR builds a valid CMSampleBuffer
        let keySample = try #require(try converter.convert(
            annexB: annexB4([validSPS, validPPS, validIDR]),
            ptsMicros: 200,
            isKeyframe: true,
            width: 1280,
            height: 800
        ))
        #expect(keySample.isKeyframe == true)
        #expect(keySample.width == 1280 && keySample.height == 800)
        #expect(keySample.formatChanged == true)
        #expect(converter.hasDecodedKeyframe == true)

        // Subsequent P-slice succeeds
        let nextSample = try #require(try converter.convert(
            annexB: annexB4([validPSlice]),
            ptsMicros: 300,
            isKeyframe: false
        ))
        #expect(nextSample.isKeyframe == false)
        #expect(nextSample.formatChanged == false)
    }

    @MainActor @Test func h264ClientDetects409ConflictWithoutVNCFallback() async throws {
        let client = BrowserBoxH264Client()
        let mockSocket = ConflictMockSocket(statusCode: 409)
        client.makeSocket = { _ in mockSocket }

        var conflictMessage: String?
        var fallbackCalled = false
        client.onConflict = { conflictMessage = $0 }
        client.onFallbackRequired = { _ in fallbackCalled = true }

        let base = try #require(URL(string: "https://mac.tail123.ts.net:8444"))
        client.connect(path: testTicket, control: true, connection: base)

        for _ in 0..<50 where conflictMessage == nil {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(conflictMessage == BrowserBoxH264Client.conflictMessage)
        #expect(fallbackCalled == false)
    }

    @MainActor @Test func refusedWatcherFallsBackInsteadOfNamingAnotherController() async throws {
        let client = BrowserBoxH264Client()
        client.makeSocket = { _ in ConflictMockSocket(statusCode: 409) }
        var conflict: String?
        var fallback: String?
        client.onConflict = { conflict = $0 }
        client.onFallbackRequired = { fallback = $0 }

        let base = try #require(URL(string: "http://127.0.0.1:49152"))
        client.connect(path: testTicket, control: false, connection: base)
        for _ in 0..<100 where fallback == nil {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(fallback != nil)
        #expect(conflict == nil)
    }

    // MARK: - Waiting for the first picture

    @MainActor @Test func slowConnectionKeepsH264WhileTheStreamArrives() async throws {
        // Two round trips and the encoder's start alone took longer than the old 2.5 s on a slow link.
        #expect(BrowserBoxH264Client.defaultFirstFrameTimeout >= .seconds(8))

        let client = BrowserBoxH264Client()
        let socket = StreamMockSocket()
        client.makeSocket = { _ in socket }
        client.firstFrameTimeout = .seconds(2)
        client.encoderStartTimeout = .seconds(2)
        var fallback: String?
        var picture = false
        client.onFallbackRequired = { fallback = $0 }
        client.onFirstFrame = { _, _, _ in picture = true }

        let base = try #require(URL(string: "http://127.0.0.1:49152"))
        client.connect(path: testTicket, control: false, connection: base)
        // The picture comes 2.4 s after the start, but never more than 1.2 s after the last sign of life.
        try await Task.sleep(for: .milliseconds(1200))
        socket.push(.meta(.init(width: 1280, height: 800, fps: 20, codec: "h264", control: false)))
        try await Task.sleep(for: .milliseconds(1200))
        socket.push(.videoAU(.init(
            ptsMicros: 1, flags: 0x01, width: 1280, height: 800, annexB: annexB4([validSPS, validPPS, validIDR])
        )))
        for _ in 0..<100 where !picture {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(picture)
        #expect(fallback == nil)
        client.disconnect()
    }

    @MainActor @Test func streamWithoutAPictureFallsBackAtTheLimit() async throws {
        let client = BrowserBoxH264Client()
        let socket = StreamMockSocket()
        client.makeSocket = { _ in socket }
        client.firstFrameTimeout = .seconds(30)
        client.encoderStartTimeout = .seconds(30)
        client.firstFrameLimit = .milliseconds(200)
        var fallback: String?
        client.onFallbackRequired = { fallback = $0 }

        let base = try #require(URL(string: "http://127.0.0.1:49152"))
        client.connect(path: testTicket, control: false, connection: base)
        for _ in 0..<200 where fallback == nil {
            socket.push(.pong(1))
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(fallback != nil)
    }

    @MainActor @Test func framesWithoutAKeyframeCannotOutrunTheLimit() async throws {
        let client = BrowserBoxH264Client()
        let socket = StreamMockSocket()
        client.makeSocket = { _ in socket }
        // The silence ends before the limit at first, and after it later on: both ways to arm the timer.
        client.firstFrameTimeout = .seconds(1)
        client.encoderStartTimeout = .seconds(1)
        client.firstFrameLimit = .milliseconds(1500)
        var fallback: String?
        var picture = false
        client.onFallbackRequired = { fallback = $0 }
        client.onFirstFrame = { _, _, _ in picture = true }

        let base = try #require(URL(string: "http://127.0.0.1:49152"))
        let start = ContinuousClock.now
        client.connect(path: testTicket, control: false, connection: base)
        // The stream never goes quiet, so only the limit can end the wait.
        while fallback == nil, ContinuousClock.now - start < .seconds(10) {
            for pts in 0..<5 {
                socket.push(.videoAU(.init(
                    ptsMicros: UInt64(pts), flags: 0x00, width: 1280, height: 800, annexB: annexB4([validPSlice])
                )))
            }
            try await Task.sleep(for: .milliseconds(2))
        }
        #expect(fallback == BrowserBoxH264Client.firstFrameTimeoutReason)
        #expect(ContinuousClock.now - start >= .milliseconds(1500))
        #expect(!picture)
        client.disconnect()
    }

    @Test func h264ComesBackAfterASlowStart() {
        let start = Date(timeIntervalSince1970: 1_000_000)
        let first = BrowserBoxH264Fallback.firstPause
        var fallback = BrowserBoxH264Fallback()
        #expect(!fallback.isActive(at: start))

        fallback.gaveUp(at: start)
        #expect(fallback.isActive(at: start.addingTimeInterval(first - 1)))
        #expect(!fallback.isActive(at: start.addingTimeInterval(first + 1)))

        // Each failure in a row doubles the pause, up to a limit; a picture starts over.
        fallback.gaveUp(at: start)
        #expect(fallback.isActive(at: start.addingTimeInterval(first + 1)))
        for _ in 0..<40 { fallback.gaveUp(at: start) }
        #expect(!fallback.isActive(at: start.addingTimeInterval(BrowserBoxH264Fallback.longestPause + 1)))
        fallback.pictureArrived()
        #expect(!fallback.isActive(at: start))

        fallback.turnOff()
        #expect(fallback.isActive(at: .distantFuture))
    }

    // MARK: - VideoCoordinateMapper & X11Keysym

    @Test func videoCoordinateMapperHandlesFlippedAndUnflippedCoordinates() {
        let viewSize = CGSize(width: 400, height: 400)
        let videoSize = CGSize(width: 1280, height: 800)
        // Aspect fit in 400x400: scale = 400/1280 = 0.3125 -> width 400, height 250, y in [75, 325].
        let fit = VideoCoordinateMapper.aspectFitRect(viewSize: viewSize, videoSize: videoSize)
        #expect(fit == CGRect(x: 0, y: 75, width: 400, height: 250))

        // UIKit (isFlipped: true): top-left of video rect is (0, 75) -> remote (0, 0).
        let iosTopLeft = VideoCoordinateMapper.mapPoint(CGPoint(x: 0, y: 75), viewSize: viewSize, videoSize: videoSize, isFlipped: true)
        #expect(iosTopLeft?.x == 0 && iosTopLeft?.y == 0)

        let iosBottomRight = VideoCoordinateMapper.mapPoint(CGPoint(x: 400, y: 325), viewSize: viewSize, videoSize: videoSize, isFlipped: true)
        #expect(iosBottomRight?.x == 1279 && iosBottomRight?.y == 799)

        // AppKit (isFlipped: false): top-left of video rect is (0, 325) -> remote (0, 0).
        let macTopLeft = VideoCoordinateMapper.mapPoint(CGPoint(x: 0, y: 325), viewSize: viewSize, videoSize: videoSize, isFlipped: false)
        #expect(macTopLeft?.x == 0 && macTopLeft?.y == 0)

        let macBottomRight = VideoCoordinateMapper.mapPoint(CGPoint(x: 400, y: 75), viewSize: viewSize, videoSize: videoSize, isFlipped: false)
        #expect(macBottomRight?.x == 1279 && macBottomRight?.y == 799)

        // Clamping outside letterbox bars.
        let clampedAbove = VideoCoordinateMapper.mapPoint(CGPoint(x: 200, y: 10), viewSize: viewSize, videoSize: videoSize, isFlipped: true)
        #expect(clampedAbove?.x == 640 && clampedAbove?.y == 0)
    }

    @Test func x11KeysymMapsASCIIControlAndUnicode() {
        #expect(X11Keysym.keysym(forCharacters: "a") == 0x0061)
        #expect(X11Keysym.keysym(forCharacters: "A") == 0x0041)
        #expect(X11Keysym.keysym(forCharacters: "\n") == X11Keysym.return)
        #expect(X11Keysym.keysym(forCharacters: "\t") == X11Keysym.tab)
        let expectedEuro: UInt32 = 0x0100_0000 | 0x20AC
        #expect(X11Keysym.keysym(forCharacters: "€") == expectedEuro)
        #expect(X11Keysym.ctrlShortcutKeysym(forLetter: "V") == 0x0076)
        #expect(X11Keysym.ctrlShortcutKeysym(forLetter: "c") == 0x0063)
    }
}
