import AppKit
import AVFoundation
import CoreMedia
import Foundation
import os
import Testing
@testable import AgentApp

private let testBot = UUID(uuidString: "2FFD6E56-0000-4000-8000-00000000H264") ?? UUID(uuidString: "2FFD6E56-0000-4000-8000-000000001234")!
private let testBotPath = "/api/browser-boxes/\(testBot.uuidString.lowercased())"
private let h264GoodTicket = "/desktop/session/" + String(repeating: "h264_", count: 8) + "xyz"
private let vncGoodTicket = "/desktop/session/" + String(repeating: "vnc9-", count: 8) + "abc"

/// Valid H.264 Constrained Baseline Level 3.1 SPS for 1280×800 (80×50 macroblocks), PPS, IDR, and P-slice NALUs.
private let validSPS = Data([0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x19, 0x64])
private let validPPS = Data([0x68, 0xCE, 0x38, 0x80])
private let validIDRSlice = Data([0x65, 0x88, 0x84, 0x00, 0x33, 0xFF])
private let validPSlice = Data([0x41, 0x9A, 0x24, 0x6C, 0x41])

private func annexB4(_ nalus: [Data]) -> Data {
    var out = Data()
    for nalu in nalus {
        out.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
        out.append(nalu)
    }
    return out
}

private func makeMockClient(_ handler: @escaping MockHTTPProtocol.Handler) -> (HerdrClient, String) {
    let (host, session) = MockHTTPProtocol.serve(handler)
    return (HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "secret-token", session: session), host)
}

private func requestJSON(_ request: URLRequest) -> [String: Any] {
    (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]) ?? [:]
}

/// Controllable in-memory WebSocket transport for deterministic H.264 client & fallback tests.
private final class MockH264Socket: BrowserBoxH264Socket, @unchecked Sendable {
    enum InboundItem: Sendable {
        case message(URLSessionWebSocketTask.Message)
        case failure(Error)
    }

    let request: URLRequest
    private let lock = OSAllocatedUnfairLock(initialState: State())
    private let inboundStream: AsyncThrowingStream<URLSessionWebSocketTask.Message, Error>
    private let inboundContinuation: AsyncThrowingStream<URLSessionWebSocketTask.Message, Error>.Continuation
    private var iterator: AsyncThrowingStream<URLSessionWebSocketTask.Message, Error>.AsyncIterator?

    private struct State {
        var resumed = false
        var cancelled = false
        var sentFrames: [Data] = []
    }

    init(request: URLRequest) {
        self.request = request
        var cont: AsyncThrowingStream<URLSessionWebSocketTask.Message, Error>.Continuation!
        inboundStream = AsyncThrowingStream { cont = $0 }
        inboundContinuation = cont
        iterator = inboundStream.makeAsyncIterator()
    }

    var resumed: Bool { lock.withLock { $0.resumed } }
    var cancelled: Bool { lock.withLock { $0.cancelled } }
    var sentFrames: [Data] { lock.withLock { $0.sentFrames } }

    func enqueueServerMessage(_ message: BrowserBoxH264Wire.ServerMessage) {
        inboundContinuation.yield(.data(BrowserBoxH264Wire.encode(message)))
    }

    func enqueueRawData(_ data: Data) {
        inboundContinuation.yield(.data(data))
    }

    func enqueueText(_ text: String) {
        inboundContinuation.yield(.string(text))
    }

    func fail(with error: Error = URLError(.networkConnectionLost)) {
        inboundContinuation.finish(throwing: error)
    }

    func resume() {
        lock.withLock { $0.resumed = true }
    }

    func receive() async throws -> URLSessionWebSocketTask.Message {
        guard var iter = iterator else { throw URLError(.cancelled) }
        defer { iterator = iter }
        guard let next = try await iter.next() else {
            throw URLError(.networkConnectionLost)
        }
        return next
    }

    func send(_ data: Data) async throws {
        lock.withLock { $0.sentFrames.append(data) }
    }

    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        lock.withLock { $0.cancelled = true }
        inboundContinuation.finish(throwing: URLError(.cancelled))
    }
}

// MARK: - 1. Wire Framing Round-Trips

@Test func h264WireServerAndClientFramesRoundTripExactBytes() throws {
    let keyframeAU = BrowserBoxH264Wire.VideoAU(
        ptsMicros: 123_456_789,
        flags: 0x01,
        width: 1280,
        height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )
    let meta = BrowserBoxH264Wire.StreamMeta(width: 1280, height: 800, fps: 60, codec: "h264", control: true)

    let serverMessages: [BrowserBoxH264Wire.ServerMessage] = [
        .meta(meta),
        .videoAU(keyframeAU),
        .clipboard("hello 🚀 zażółć"),
        .pong(9_876_543_210),
        .unknown(type: 0x7F, payload: Data([1, 2, 3]))
    ]

    // 1:1 round-trip
    for expected in serverMessages {
        let encoded = BrowserBoxH264Wire.encode(expected)
        var decoder = BrowserBoxH264Wire.FrameDecoder()
        let decoded = try decoder.decodeServerMessages(encoded)
        #expect(decoded == [expected])
        #expect(decoder.bufferedByteCount == 0)
    }

    // Verify exact byte layout of client frames
    let pauseFrame = BrowserBoxH264Wire.encode(.pause(true))
    #expect(Array(pauseFrame) == [0x10, 0, 0, 0, 1, 1])

    let keyframeReqFrame = BrowserBoxH264Wire.encode(.keyframeRequest)
    #expect(Array(keyframeReqFrame) == [0x11, 0, 0, 0, 0])

    let pingFrame = BrowserBoxH264Wire.encode(.ping(0x0102_0304_0506_0708))
    #expect(Array(pingFrame) == [0x12, 0, 0, 0, 8, 1, 2, 3, 4, 5, 6, 7, 8])

    let pointerFrame = BrowserBoxH264Wire.encode(.pointer(x: 0x0500, y: 0x0320, buttonMask: 0x05))
    #expect(Array(pointerFrame) == [0x20, 0, 0, 0, 5, 0x05, 0x00, 0x03, 0x20, 0x05])

    let keyFrame = BrowserBoxH264Wire.encode(.key(down: true, keysym: 0x0000_FF0D))
    #expect(Array(keyFrame) == [0x21, 0, 0, 0, 5, 1, 0x00, 0x00, 0xFF, 0x0D])

    let clipboardFrame = BrowserBoxH264Wire.encode(BrowserBoxH264Wire.ClientMessage.clipboard("abc"))
    #expect(Array(clipboardFrame) == [0x22, 0, 0, 0, 3, 0x61, 0x62, 0x63])

    // Decode all client frames back
    let clientMessages: [BrowserBoxH264Wire.ClientMessage] = [
        .pause(false), .pause(true), .keyframeRequest, .ping(42),
        .pointer(x: 640, y: 400, buttonMask: BrowserBoxH264Wire.PointerButton.left | BrowserBoxH264Wire.PointerButton.wheelDown),
        .key(down: true, keysym: X11KeysymMapper.controlLeft),
        .key(down: false, keysym: 0x0076),
        .clipboard("clipboard-text")
    ]
    for msg in clientMessages {
        let encoded = BrowserBoxH264Wire.encode(msg)
        var decoder = BrowserBoxH264Wire.FrameDecoder()
        let raw = try decoder.append(encoded)
        #expect(raw.count == 1)
        let decoded = try BrowserBoxH264Wire.decodeClient(type: raw[0].type, payload: raw[0].payload)
        #expect(decoded == msg)
    }
}

@Test func h264WireReassemblesSplitAndConcatenatedChunksAndEnforcesLimits() throws {
    let m1 = BrowserBoxH264Wire.ServerMessage.meta(.init(width: 1280, height: 800, fps: 60, codec: "h264", control: false))
    let m2 = BrowserBoxH264Wire.ServerMessage.pong(777)
    let m3 = BrowserBoxH264Wire.ServerMessage.clipboard("split-across-chunks")

    var combined = Data()
    combined.append(BrowserBoxH264Wire.encode(m1))
    combined.append(BrowserBoxH264Wire.encode(m2))
    combined.append(BrowserBoxH264Wire.encode(m3))

    // Concatenated in one chunk
    var oneShot = BrowserBoxH264Wire.FrameDecoder()
    #expect(try oneShot.decodeServerMessages(combined) == [m1, m2, m3])
    #expect(oneShot.bufferedByteCount == 0)

    // Split byte-by-byte across headers and payloads
    var byteByByte = BrowserBoxH264Wire.FrameDecoder()
    var collected: [BrowserBoxH264Wire.ServerMessage] = []
    for byte in combined {
        collected.append(contentsOf: try byteByByte.decodeServerMessages(Data([byte])))
    }
    #expect(collected == [m1, m2, m3])
    #expect(byteByByte.bufferedByteCount == 0)

    // Payload size limit enforced
    var strictDecoder = BrowserBoxH264Wire.FrameDecoder(maxPayloadLength: 16)
    let oversizedHeader = Data([0x02, 0x00, 0x00, 0x00, 0x11]) // len = 17 > 16
    #expect(throws: BrowserBoxH264Wire.WireError.payloadTooLarge(17)) {
        _ = try strictDecoder.append(oversizedHeader)
    }

    // Clipboard UTF-8 capping at 512 KiB respects multi-byte Unicode scalar boundaries
    let emoji = "😀" // 4 UTF-8 bytes
    let huge = String(repeating: emoji, count: (BrowserBoxH264Wire.maxClipboardBytes / 4) + 100)
    let capped = BrowserBoxH264Wire.capUTF8(huge)
    #expect(capped.count == BrowserBoxH264Wire.maxClipboardBytes)
    #expect(String(data: capped, encoding: .utf8) != nil)

    let oddLimit = BrowserBoxH264Wire.capUTF8("a😀b", maxBytes: 3)
    #expect(String(data: oddLimit, encoding: .utf8) == "a")
}

// MARK: - 2. Annex-B -> AVCC + CoreMedia CMSampleBuffer Creation

@Test func h264AnnexBConverterCreatesValidFormatDescriptionAndSampleBuffers() throws {
    let converter = H264AnnexBConverter()

    // Non-IDR P-frame before SPS+PPS / first IDR is cleanly ignored (returns nil)
    let earlyP = BrowserBoxH264Wire.VideoAU(
        ptsMicros: 1_000,
        flags: 0x00,
        width: 1280,
        height: 800,
        annexB: annexB4([validPSlice])
    )
    #expect(try converter.convert(earlyP) == nil)
    #expect(converter.formatDescription == nil)
    #expect(!converter.hasDecodedKeyframe)

    // Mixed 4-byte and 3-byte start codes parse identically
    var mixedAnnexB = Data()
    mixedAnnexB.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
    mixedAnnexB.append(validSPS)
    mixedAnnexB.append(contentsOf: [0x00, 0x00, 0x01])
    mixedAnnexB.append(validPPS)
    mixedAnnexB.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
    mixedAnnexB.append(validIDRSlice)

    let split = H264AnnexBConverter.splitAnnexBNALUs(mixedAnnexB)
    #expect(split == [validSPS, validPPS, validIDRSlice])

    let idrAU = BrowserBoxH264Wire.VideoAU(
        ptsMicros: 16_667,
        flags: 0x01,
        width: 1280,
        height: 800,
        annexB: mixedAnnexB
    )
    let idrSample = try #require(try converter.convert(idrAU))
    #expect(idrSample.isKeyframe)
    #expect(idrSample.formatChanged)
    #expect(idrSample.width == 1280 && idrSample.height == 800)
    #expect(converter.hasDecodedKeyframe)

    // Verify real CMVideoFormatDescription dimensions from SPS/PPS
    let desc = try #require(converter.formatDescription)
    let dims = CMVideoFormatDescriptionGetDimensions(desc)
    #expect(dims.width == 1280 && dims.height == 800)

    // Verify CMSampleBuffer presentation timestamp, DisplayImmediately attachment, and AVCC length prefix
    let pts = CMSampleBufferGetPresentationTimeStamp(idrSample.sampleBuffer)
    #expect(pts.value == 16_667 && pts.timescale == 1_000_000)

    let attachments = try #require(CMSampleBufferGetSampleAttachmentsArray(idrSample.sampleBuffer, createIfNecessary: false))
    let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFDictionary.self) as NSDictionary
    #expect((dict[kCMSampleAttachmentKey_DisplayImmediately as String] as? Bool) == true)
    #expect((dict[kCMSampleAttachmentKey_NotSync as String] as? Bool) == false)

    let blockBuffer = try #require(CMSampleBufferGetDataBuffer(idrSample.sampleBuffer))
    var dataLen = 0
    var dataPtr: UnsafeMutablePointer<CChar>?
    let status = CMBlockBufferGetDataPointer(blockBuffer, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &dataLen, dataPointerOut: &dataPtr)
    #expect(status == kCMBlockBufferNoErr)
    let avccBytes = Data(bytes: try #require(dataPtr), count: dataLen)
    #expect(avccBytes == H264AnnexBConverter.avccData(fromSliceNALUs: [validIDRSlice]))
    // 4-byte big-endian length prefix for 6-byte IDR slice
    #expect(Array(avccBytes.prefix(4)) == [0x00, 0x00, 0x00, UInt8(validIDRSlice.count)])

    // Subsequent P-frame reuses cached formatDescription without formatChanged and sets NotSync = true
    let pAU = BrowserBoxH264Wire.VideoAU(
        ptsMicros: 33_333,
        flags: 0x00,
        width: 1280,
        height: 800,
        annexB: annexB4([validPSlice])
    )
    let pSample = try #require(try converter.convert(pAU))
    #expect(!pSample.isKeyframe)
    #expect(!pSample.formatChanged)
    let pAttachments = try #require(CMSampleBufferGetSampleAttachmentsArray(pSample.sampleBuffer, createIfNecessary: false))
    let pDict = unsafeBitCast(CFArrayGetValueAtIndex(pAttachments, 0), to: CFDictionary.self) as NSDictionary
    #expect((pDict[kCMSampleAttachmentKey_DisplayImmediately as String] as? Bool) == true)
    #expect((pDict[kCMSampleAttachmentKey_NotSync as String] as? Bool) == true)

    // After reset(), P-frames are gated until the next IDR arrives
    converter.reset(clearParameterSets: false)
    #expect(try converter.convert(pAU) == nil)
    #expect(try converter.convert(idrAU) != nil)
}

// MARK: - 3. VideoCoordinateMapper

@Test func videoCoordinateMapperHandlesExactLetterboxedPillarboxedAndClampedClicks() throws {
    let video = CGSize(width: 1280, height: 800)

    // Exact-fit 0.5x view (640×400), standard AppKit bottom-left origin (isFlipped: false)
    let exactView = CGSize(width: 640, height: 400)
    #expect(VideoCoordinateMapper.aspectFitRect(viewSize: exactView, videoSize: video) == CGRect(x: 0, y: 0, width: 640, height: 400))
    let exactTopLeft = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 0, y: 400), viewSize: exactView, videoSize: video))
    #expect(exactTopLeft.x == 0 && exactTopLeft.y == 0)
    let exactCenter = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 320, y: 200), viewSize: exactView, videoSize: video))
    #expect(exactCenter.x == 640 && exactCenter.y == 400)
    let exactBottomRight = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 640, y: 0), viewSize: exactView, videoSize: video))
    #expect(exactBottomRight.x == 1279 && exactBottomRight.y == 799)

    // Letterboxed (tall view 1280×1000 -> top/bottom bars of 100pt each)
    let tallView = CGSize(width: 1280, height: 1000)
    #expect(VideoCoordinateMapper.aspectFitRect(viewSize: tallView, videoSize: video) == CGRect(x: 0, y: 100, width: 1280, height: 800))
    let topBarClick = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 640, y: 950), viewSize: tallView, videoSize: video))
    #expect(topBarClick.x == 640 && topBarClick.y == 0)
    let bottomBarClick = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 640, y: 50), viewSize: tallView, videoSize: video))
    #expect(bottomBarClick.x == 640 && bottomBarClick.y == 799)
    let letterboxCenter = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 640, y: 500), viewSize: tallView, videoSize: video))
    #expect(letterboxCenter.x == 640 && letterboxCenter.y == 400)

    // Pillarboxed (wide view 1600×800 -> left/right bars of 160pt each)
    let wideView = CGSize(width: 1600, height: 800)
    #expect(VideoCoordinateMapper.aspectFitRect(viewSize: wideView, videoSize: video) == CGRect(x: 160, y: 0, width: 1280, height: 800))
    let leftBarClick = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 20, y: 400), viewSize: wideView, videoSize: video))
    #expect(leftBarClick.x == 0 && leftBarClick.y == 400)
    let rightBarClick = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 1580, y: 400), viewSize: wideView, videoSize: video))
    #expect(rightBarClick.x == 1279 && rightBarClick.y == 400)
    let pillarTopLeft = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 160, y: 800), viewSize: wideView, videoSize: video))
    #expect(pillarTopLeft.x == 0 && pillarTopLeft.y == 0)

    // Flipped coordinates (top-left origin)
    let flippedTopLeft = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 160, y: 0), viewSize: wideView, videoSize: video, isFlipped: true))
    #expect(flippedTopLeft.x == 0 && flippedTopLeft.y == 0)
    let flippedBottomRight = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 1440, y: 800), viewSize: wideView, videoSize: video, isFlipped: true))
    #expect(flippedBottomRight.x == 1279 && flippedBottomRight.y == 799)

    // Out-of-bounds negative & huge points clamp cleanly, 0×0 bounds returns nil
    let clampedNeg = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: -500, y: -500), viewSize: exactView, videoSize: video))
    #expect(clampedNeg.x == 0 && clampedNeg.y == 799)
    let clampedHuge = try #require(VideoCoordinateMapper.mapPoint(CGPoint(x: 9999, y: 9999), viewSize: exactView, videoSize: video))
    #expect(clampedHuge.x == 1279 && clampedHuge.y == 0)
    #expect(VideoCoordinateMapper.mapPoint(CGPoint(x: 10, y: 10), viewSize: .zero, videoSize: video) == nil)
}

// MARK: - 4. X11KeysymMapper & Direct Native Shortcuts

@Test func x11KeysymMapperCoversASCIIShiftArrowsSpecialsModifiersAndUnicode() throws {
    // ASCII & Shift
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "a", charactersIgnoringModifiers: "a", modifierFlags: []) == 0x0061)
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "A", charactersIgnoringModifiers: "a", modifierFlags: [.shift]) == 0x0041)
    #expect(X11KeysymMapper.keysym(keyCode: 18, characters: "!", charactersIgnoringModifiers: "1", modifierFlags: [.shift]) == 0x0021)
    #expect(X11KeysymMapper.keysym(keyCode: 49, characters: " ", charactersIgnoringModifiers: " ", modifierFlags: []) == 0x0020)

    // Control+C uses charactersIgnoringModifiers instead of \u{03}
    #expect(X11KeysymMapper.keysym(keyCode: 8, characters: "\u{03}", charactersIgnoringModifiers: "c", modifierFlags: [.control]) == 0x0063)

    // Navigation & editing specials
    #expect(X11KeysymMapper.keysym(keyCode: 0x24, characters: "\r", charactersIgnoringModifiers: "\r", modifierFlags: []) == 0xFF0D) // Return
    #expect(X11KeysymMapper.keysym(keyCode: 0x30, characters: "\t", charactersIgnoringModifiers: "\t", modifierFlags: []) == 0xFF09) // Tab
    #expect(X11KeysymMapper.keysym(keyCode: 0x33, characters: "\u{7F}", charactersIgnoringModifiers: "\u{7F}", modifierFlags: []) == 0xFF08) // BackSpace
    #expect(X11KeysymMapper.keysym(keyCode: 0x75, characters: "\u{F728}", charactersIgnoringModifiers: "\u{F728}", modifierFlags: []) == 0xFFFF) // Delete
    #expect(X11KeysymMapper.keysym(keyCode: 0x35, characters: "\u{1B}", charactersIgnoringModifiers: "\u{1B}", modifierFlags: []) == 0xFF1B) // Escape
    #expect(X11KeysymMapper.keysym(keyCode: 0x7B, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF51) // Left
    #expect(X11KeysymMapper.keysym(keyCode: 0x7E, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF52) // Up
    #expect(X11KeysymMapper.keysym(keyCode: 0x7C, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF53) // Right
    #expect(X11KeysymMapper.keysym(keyCode: 0x7D, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF54) // Down
    #expect(X11KeysymMapper.keysym(keyCode: 0x73, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF50) // Home
    #expect(X11KeysymMapper.keysym(keyCode: 0x77, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF57) // End
    #expect(X11KeysymMapper.keysym(keyCode: 0x74, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF55) // PageUp
    #expect(X11KeysymMapper.keysym(keyCode: 0x79, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFF56) // PageDown
    #expect(X11KeysymMapper.keysym(keyCode: 0x7A, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFFBE) // F1
    #expect(X11KeysymMapper.keysym(keyCode: 0x6F, characters: nil, charactersIgnoringModifiers: nil, modifierFlags: []) == 0xFFC9) // F12

    // Unicode: Latin-1 direct, >= U+0100 uses 0x01000000 | scalar
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "é", charactersIgnoringModifiers: "e", modifierFlags: []) == 0x00E9)
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "ł", charactersIgnoringModifiers: "l", modifierFlags: [.option]) == 0x0100_0142)
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "€", charactersIgnoringModifiers: "2", modifierFlags: [.option]) == 0x0100_20AC)
    #expect(X11KeysymMapper.keysym(keyCode: 0, characters: "😀", charactersIgnoringModifiers: "😀", modifierFlags: []) == 0x0101_F600)

    // Modifier transitions
    let shiftDown = X11KeysymMapper.modifierTransitions(previous: [], current: [.shift], keyCode: 0x38)
    #expect(shiftDown == [.init(keysym: X11KeysymMapper.shiftLeft, down: true)])
    let shiftRightUp = X11KeysymMapper.modifierTransitions(previous: [.shift], current: [], keyCode: 0x3C)
    #expect(shiftRightUp == [.init(keysym: X11KeysymMapper.shiftRight, down: false)])

    // NSEvent integration
    let enterEvent = try #require(NSEvent.keyEvent(
        with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
        context: nil, characters: "\r", charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 0x24
    ))
    #expect(X11KeysymMapper.keysym(for: enterEvent) == 0xFF0D)

    // Cmd+C/V/X/A shortcut keysyms
    #expect(X11KeysymMapper.ctrlShortcutKeysym(forLetter: "c") == 0x0063)
    #expect(X11KeysymMapper.ctrlShortcutKeysym(forLetter: "v") == 0x0076)
    #expect(X11KeysymMapper.ctrlShortcutKeysym(forLetter: "x") == 0x0078)
    #expect(X11KeysymMapper.ctrlShortcutKeysym(forLetter: "a") == 0x0061)
}

@Test func socketRequestSetsMatchingOriginAndHostHeaders() throws {
    let loopback = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "http://127.0.0.1:49152")!))
    #expect(loopback.url?.absoluteString == "ws://127.0.0.1:49152" + h264GoodTicket)
    #expect(loopback.value(forHTTPHeaderField: "Host") == "127.0.0.1:49152")
    #expect(loopback.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:49152")

    let tailscale = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://sb.tail9861ea.ts.net:8444")!))
    #expect(tailscale.url?.absoluteString == "wss://sb.tail9861ea.ts.net:8444" + h264GoodTicket)
    #expect(tailscale.value(forHTTPHeaderField: "Host") == "sb.tail9861ea.ts.net:8444")
    #expect(tailscale.value(forHTTPHeaderField: "Origin") == "https://sb.tail9861ea.ts.net:8444")

    let tailscaleDefaultPort = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://sb.tail9861ea.ts.net")!))
    #expect(tailscaleDefaultPort.value(forHTTPHeaderField: "Host") == "sb.tail9861ea.ts.net")
    #expect(tailscaleDefaultPort.value(forHTTPHeaderField: "Origin") == "https://sb.tail9861ea.ts.net")
}

// MARK: - 5. Status Negotiation, Native Input/Clipboard, and Automatic VNC Fallback

@Test func browserBoxStatusDecodesOptionalStreamsAndTicketSendsOptionalProtocol() async throws {
    let (c, host) = makeMockClient { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == testBotPath {
            return (200, ["state": "running", "can_resume": true, "streams": ["vnc", "h264"]])
        }
        if request.httpMethod == "POST", request.url?.path == testBotPath {
            return (200, ["path": h264GoodTicket])
        }
        return (404, Data())
    }

    let status = try await c.browserBoxStatus(bot: testBot)
    #expect(status.state == .running)
    #expect(status.canResume)
    #expect(status.streams == ["vnc", "h264"])
    #expect(status.supportsH264)

    _ = try await c.browserBoxTicket(bot: testBot, control: true, existingOnly: true, protocol: "h264")
    _ = try await c.browserBoxTicket(bot: testBot, control: false)

    let posts = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }
    #expect(posts.count == 2)
    #expect(requestJSON(posts[0])["protocol"] as? String == "h264")
    #expect(requestJSON(posts[0])["control"] as? Bool == true)
    #expect(requestJSON(posts[0])["existing_only"] as? Bool == true)
    #expect(requestJSON(posts[1])["protocol"] == nil)

    // Older server omitting "streams" defaults to ["vnc"] and supportsH264 == false
    let (older, _) = makeMockClient { _ in (200, ["state": "running"]) }
    let olderStatus = try await older.browserBoxStatus(bot: testBot)
    #expect(olderStatus.streams == nil)
    #expect(olderStatus.availableStreams == ["vnc"])
    #expect(!olderStatus.supportsH264)
}

@MainActor @Test func modelUsesVNCWhenServerOmitsStreams() async throws {
    _ = NSApplication.shared
    let (c, host) = makeMockClient { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == testBotPath {
            return (200, ["state": "running"])
        }
        if request.httpMethod == "POST", request.url?.path == testBotPath {
            return (200, ["path": vncGoodTicket])
        }
        return (404, Data())
    }

    let model = BrowserBoxModel(bot: testBot)
    model.client = { c }
    model.reachable = { _ in true }
    model.attach()
    await model.refresh()

    #expect(!model.serverSupportsH264)
    #expect(!model.shouldUseH264)
    #expect(model.viewer.transport == .vnc)
    #expect(!model.viewer.hasNativeView)
    #expect(model.viewer.hasWebView)

    let post = try #require(MockHTTPProtocol.recorded(host).first { $0.httpMethod == "POST" })
    #expect(requestJSON(post)["protocol"] == nil)
    model.close()
}

@MainActor @Test func modelUsesNativeH264WithoutInstantiatingWebViewAndHandlesClipboardAndShortcuts() async throws {
    _ = NSApplication.shared
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)

    let (c, host) = makeMockClient { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == testBotPath {
            return (200, ["state": "running", "streams": ["vnc", "h264"]])
        }
        if request.httpMethod == "POST", request.url?.path == testBotPath {
            return (200, ["path": h264GoodTicket])
        }
        return (404, Data())
    }

    let model = BrowserBoxModel(bot: testBot)
    model.client = { c }
    model.reachable = { _ in true }
    model.viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    var macText: String? = "hello-mac"
    var macChangeCount = 1
    var writtenPasteboard: [String] = []
    model.viewer.readPasteboard = { (macText, macChangeCount) }
    model.viewer.writePasteboard = { text in
        writtenPasteboard.append(text)
        macText = text
        macChangeCount += 1
        return macChangeCount
    }

    model.attach()
    await model.refresh()

    #expect(model.serverSupportsH264)
    #expect(model.shouldUseH264)
    #expect(model.viewer.transport == .h264)
    #expect(model.viewer.hasNativeView)
    // Critical memory guarantee: WKWebView is NEVER instantiated on H.264-capable servers!
    #expect(!model.viewer.hasWebView)

    let post = try #require(MockHTTPProtocol.recorded(host).first { $0.httpMethod == "POST" })
    #expect(requestJSON(post)["protocol"] as? String == "h264")

    let mockSocket = try #require(socketBox.withLock { $0 })
    #expect(mockSocket.resumed)
    #expect(mockSocket.request.value(forHTTPHeaderField: "Origin")?.hasPrefix("http://") == true)

    // Deliver META + valid IDR keyframe -> transitions to .controlling without fallback
    mockSocket.enqueueServerMessage(.meta(.init(width: 1280, height: 800, fps: 60, codec: "h264", control: true)))
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 10_000,
        flags: 0x01,
        width: 1280,
        height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))

    let deadline = Date().addingTimeInterval(3)
    while Date() < deadline && model.viewer.link != .controlling {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(model.viewer.link == .controlling)
    #expect(!model.viewer.hasWebView)

    // Inbound server CLIPBOARD updates NSPasteboard once and does not echo back
    mockSocket.enqueueServerMessage(.clipboard("copied-in-chrome"))
    let clipDeadline = Date().addingTimeInterval(2)
    while Date() < clipDeadline && writtenPasteboard.isEmpty {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(writtenPasteboard == ["copied-in-chrome"])
    model.viewer.syncClipboardToRemote() // Same changeCount -> must NOT echo back!

    // Cmd+V sends binary CLIPBOARD followed immediately by Ctrl+V KEY frames in FIFO order (no 80ms JS delay)
    macText = "fresh-native-paste"
    macChangeCount += 1
    let cmdV = try #require(NSEvent.keyEvent(
        with: .keyDown, location: .zero, modifierFlags: .command, timestamp: 0, windowNumber: 0,
        context: nil, characters: "v", charactersIgnoringModifiers: "v", isARepeat: false, keyCode: 9
    ))
    #expect(model.viewer.handleCommandShortcut(cmdV))

    let sendDeadline = Date().addingTimeInterval(2)
    var decodedSent: [BrowserBoxH264Wire.ClientMessage] = []
    while Date() < sendDeadline {
        decodedSent = mockSocket.sentFrames.compactMap { data -> BrowserBoxH264Wire.ClientMessage? in
            var dec = BrowserBoxH264Wire.FrameDecoder()
            guard let raw = try? dec.append(data).first else { return nil }
            return try? BrowserBoxH264Wire.decodeClient(type: raw.type, payload: raw.payload)
        }
        if decodedSent.contains(.key(down: false, keysym: X11KeysymMapper.controlLeft)) { break }
        try await Task.sleep(for: .milliseconds(15))
    }

    // Verify no echo of "copied-in-chrome" and exact FIFO order of fresh paste + Ctrl+V
    #expect(!decodedSent.contains(.clipboard("copied-in-chrome")))
    let pasteIdx = try #require(decodedSent.firstIndex(of: .clipboard("fresh-native-paste")))
    let tail = Array(decodedSent[pasteIdx...])
    #expect(tail == [
        .clipboard("fresh-native-paste"),
        .key(down: true, keysym: X11KeysymMapper.controlLeft),
        .key(down: true, keysym: 0x0076),
        .key(down: false, keysym: 0x0076),
        .key(down: false, keysym: X11KeysymMapper.controlLeft)
    ])

    model.close()
}

@MainActor @Test func modelAutomaticallyFallsBackToVNCWhenH264FailsBeforeFirstKeyframe() async throws {
    _ = NSApplication.shared
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)

    let (c, host) = makeMockClient { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == testBotPath {
            return (200, ["state": "running", "streams": ["vnc", "h264"]])
        }
        if request.httpMethod == "POST", request.url?.path == testBotPath {
            let body = requestJSON(request)
            if (body["protocol"] as? String) == "h264" {
                return (200, ["path": h264GoodTicket])
            }
            return (200, ["path": vncGoodTicket])
        }
        return (404, Data())
    }

    let model = BrowserBoxModel(bot: testBot)
    model.client = { c }
    model.reachable = { _ in true }
    model.viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .milliseconds(80)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    model.attach()
    await model.refresh()

    // Initially tries H.264 without instantiating WKWebView
    #expect(model.viewer.transport == .h264)
    #expect(!model.viewer.hasWebView)
    #expect(socketBox.withLock { $0 } != nil)

    // No keyframe arrives within 80ms -> automatically falls back to VNC with a fresh ticket!
    let deadline = Date().addingTimeInterval(3)
    while Date() < deadline && (!model.h264FallbackTriggered || !model.viewer.hasWebView) {
        try await Task.sleep(for: .milliseconds(20))
    }

    #expect(model.h264FallbackTriggered)
    #expect(!model.shouldUseH264)
    #expect(model.viewer.transport == .vnc)
    #expect(model.viewer.hasWebView)
    #expect(model.viewer.activeScreenView === model.viewer.webView)

    let posts = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }
    #expect(posts.count >= 2)
    #expect(requestJSON(posts[0])["protocol"] as? String == "h264")
    #expect(requestJSON(posts[1])["protocol"] == nil)

    model.close()
}

@MainActor @Test func modelAutomaticallyFallsBackToVNCWhenH264SocketClosesBeforeFirstKeyframe() async throws {
    _ = NSApplication.shared
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)

    let (c, host) = makeMockClient { request -> (Int, Any) in
        if request.httpMethod == "GET", request.url?.path == testBotPath {
            return (200, ["state": "running", "streams": ["vnc", "h264"]])
        }
        if request.httpMethod == "POST", request.url?.path == testBotPath {
            return (200, ["path": (requestJSON(request)["protocol"] as? String) == "h264" ? h264GoodTicket : vncGoodTicket])
        }
        return (404, Data())
    }

    let model = BrowserBoxModel(bot: testBot)
    model.client = { c }
    model.reachable = { _ in true }
    model.viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(10)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    model.attach()
    await model.refresh()

    let mockSocket = try #require(socketBox.withLock { $0 })
    mockSocket.fail(with: URLError(.badServerResponse))

    let deadline = Date().addingTimeInterval(3)
    while Date() < deadline && (!model.h264FallbackTriggered || !model.viewer.hasWebView) {
        try await Task.sleep(for: .milliseconds(20))
    }

    #expect(model.h264FallbackTriggered)
    #expect(model.viewer.transport == .vnc)
    #expect(model.viewer.hasWebView)
    let posts = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }
    #expect(posts.count >= 2)
    #expect(requestJSON(posts[1])["protocol"] == nil)

    model.close()
}

// MARK: - 6. Reparenting BrowserBoxNativeView Without Reconnecting or 0×0 Crashes

@MainActor @Test func reparentingNativeViewAcrossContainersDoesNotReconnectOrCrashOnZeroBounds() throws {
    _ = NSApplication.shared
    let socketCount = OSAllocatedUnfairLock(initialState: 0)
    let viewer = BrowserBoxViewer()
    viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(30)
        client.makeSocket = { req in
            socketCount.withLock { $0 += 1 }
            return MockH264Socket(request: req)
        }
        return client
    }

    viewer.show(
        path: h264GoodTicket,
        control: false,
        connection: URL(string: "http://127.0.0.1:49152")!,
        transport: .h264
    )
    let nativeView = try #require(viewer.activeScreenView as? BrowserBoxNativeView)
    #expect(!viewer.hasWebView)
    #expect(nativeView.acceptsFirstMouse(for: nil))
    #expect(!nativeView.mouseDownCanMoveWindow)
    #expect(nativeView.displayLayer.videoGravity == .resizeAspect)
    #expect(!nativeView.displayLayer.preventsDisplaySleepDuringVideoPlayback)
    #expect(socketCount.withLock { $0 } == 1)

    // 0×0 layout and click ripple must never crash or divide by zero
    nativeView.frame = .zero
    nativeView.layoutSubtreeIfNeeded()
    nativeView.showClickRipple(at: .zero, isRightClick: false)

    let mainWindow = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 1200, height: 800),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let root = NSView(frame: NSRect(x: 0, y: 0, width: 1200, height: 800))
    let inspectorHost = BrowserBoxScreenHost(frame: NSRect(x: 840, y: 400, width: 340, height: 212))
    let overlayHost = BrowserBoxScreenHost(frame: NSRect(x: 20, y: 40, width: 1160, height: 725))
    let zeroHost = BrowserBoxScreenHost(frame: .zero)
    root.addSubview(inspectorHost)
    root.addSubview(zeroHost)
    mainWindow.contentView = root

    // Mount in inspector host
    inspectorHost.attach(nativeView)
    #expect(nativeView.superview === inspectorHost)
    #expect(nativeView.frame == inspectorHost.bounds)
    #expect(nativeView.displayLayer.frame == nativeView.bounds)

    // A 0×0 host must NOT steal the live native view
    zeroHost.attach(nativeView)
    #expect(nativeView.superview === inspectorHost)

    // Expand into overlay host -> exact same native view reparents with zero socket reconnects
    root.addSubview(overlayHost)
    overlayHost.attach(nativeView)
    #expect(nativeView.superview === overlayHost)
    #expect(nativeView.frame == overlayHost.bounds)
    #expect(nativeView.displayLayer.frame == nativeView.bounds)
    #expect(socketCount.withLock { $0 } == 1)

    // Pop out into floating NSWindow -> exact same native view reparents across windows without reconnecting
    let floatingWindow = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: 960, height: 600),
        styleMask: [.titled],
        backing: .buffered,
        defer: false
    )
    let floatingHost = BrowserBoxScreenHost(frame: NSRect(x: 0, y: 0, width: 960, height: 600))
    floatingWindow.contentView = floatingHost
    floatingHost.attach(nativeView)
    #expect(nativeView.superview === floatingHost)
    #expect(nativeView.window === floatingWindow)
    #expect(nativeView.frame == floatingHost.bounds)
    #expect(nativeView.displayLayer.frame == nativeView.bounds)
    #expect(socketCount.withLock { $0 } == 1)
    #expect(!viewer.hasWebView)

    viewer.disconnect()
}
