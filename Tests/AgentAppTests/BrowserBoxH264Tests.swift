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

/// Deterministic, thread-safe renderer mock so unit tests do not rely on real VideoToolbox accepting
/// minimal synthetic H.264 slices (and can deterministically exercise backpressure / flush / failure paths).
private final class MockVideoRenderer: BrowserBoxVideoRenderer, @unchecked Sendable {
    private struct State {
        var status: AVQueuedSampleBufferRenderingStatus = .rendering
        var requiresFlushToResumeDecoding = false
        var isReadyForMoreMediaData = true
        var failOnNextEnqueue = false
        var enqueuedCount = 0
        var flushCount = 0
        var flushRemovingImageCount = 0
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    var status: AVQueuedSampleBufferRenderingStatus {
        get { lock.withLock { $0.status } }
        set { lock.withLock { $0.status = newValue } }
    }
    var requiresFlushToResumeDecoding: Bool {
        get { lock.withLock { $0.requiresFlushToResumeDecoding } }
        set { lock.withLock { $0.requiresFlushToResumeDecoding = newValue } }
    }
    var isReadyForMoreMediaData: Bool {
        get { lock.withLock { $0.isReadyForMoreMediaData } }
        set { lock.withLock { $0.isReadyForMoreMediaData = newValue } }
    }
    var failOnNextEnqueue: Bool {
        get { lock.withLock { $0.failOnNextEnqueue } }
        set { lock.withLock { $0.failOnNextEnqueue = newValue } }
    }
    var enqueuedCount: Int { lock.withLock { $0.enqueuedCount } }
    var flushCount: Int { lock.withLock { $0.flushCount } }
    var flushRemovingImageCount: Int { lock.withLock { $0.flushRemovingImageCount } }

    func enqueue(_ sampleBuffer: CMSampleBuffer) {
        lock.withLock { state in
            state.enqueuedCount += 1
            if state.failOnNextEnqueue {
                state.failOnNextEnqueue = false
                state.status = .failed
            }
        }
    }

    func flush() {
        lock.withLock { state in
            state.flushCount += 1
            state.status = .rendering
            state.requiresFlushToResumeDecoding = false
        }
    }

    func flushRemovingDisplayedImage() {
        lock.withLock { state in
            state.flushRemovingImageCount += 1
            state.status = .rendering
            state.requiresFlushToResumeDecoding = false
        }
    }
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
        var sendError: Error?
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
    var sendError: Error? {
        get { lock.withLock { $0.sendError } }
        set { lock.withLock { $0.sendError = newValue } }
    }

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
        if let err = lock.withLock({ $0.sendError }) {
            throw err
        }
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

    let tailscale = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://box.tail1234.ts.net:8444")!))
    #expect(tailscale.url?.absoluteString == "wss://box.tail1234.ts.net:8444" + h264GoodTicket)
    #expect(tailscale.value(forHTTPHeaderField: "Host") == "box.tail1234.ts.net:8444")
    #expect(tailscale.value(forHTTPHeaderField: "Origin") == "https://box.tail1234.ts.net:8444")

    let tailscaleDefaultPort = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://box.tail1234.ts.net")!))
    #expect(tailscaleDefaultPort.value(forHTTPHeaderField: "Host") == "box.tail1234.ts.net")
    #expect(tailscaleDefaultPort.value(forHTTPHeaderField: "Origin") == "https://box.tail1234.ts.net")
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
    let mockRenderer = MockVideoRenderer()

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
    model.viewer.makeNativeView = {
        BrowserBoxNativeView(frame: .zero, renderer: mockRenderer)
    }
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
    #expect(mockRenderer.enqueuedCount == 1)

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
    let deadline = Date().addingTimeInterval(5)
    while Date() < deadline && (
        !model.h264FallbackTriggered
            || !model.viewer.hasWebView
            || MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count < 2
    ) {
        try await Task.sleep(for: .milliseconds(20))
    }

    #expect(model.h264FallbackTriggered)
    #expect(!model.shouldUseH264)
    // Only for a while: one slow start must not keep this screen on VNC until the app quits.
    #expect(!model.h264Fallback.isActive(at: .now.addingTimeInterval(BrowserBoxH264Fallback.firstPause + 1)))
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

    let deadline = Date().addingTimeInterval(5)
    while Date() < deadline && (
        !model.h264FallbackTriggered
            || !model.viewer.hasWebView
            || MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "POST" }.count < 2
    ) {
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

// MARK: - VNC screens that do not finish opening

/// A viewer that is opening a VNC screen, and the attempt its page was given. Its scripts run nowhere.
@MainActor private func openingVNCViewer(control: Bool) throws -> (viewer: BrowserBoxViewer, attempt: String) {
    let viewer = BrowserBoxViewer()
    var scripts: [String] = []
    viewer.evaluateJS = { scripts.append($0) }
    viewer.readPasteboard = { (nil, 0) }
    viewer.show(path: vncGoodTicket, control: control, connection: URL(string: "http://127.0.0.1:49152")!, transport: .vnc)
    viewer.received(["event": "ready"])
    let sent = scripts.last(where: { $0.contains("connect.apply") })
    let connect = try #require(sent)
    let found = connect.range(of: "[0-9A-F]{8}(-[0-9A-F]{4}){3}-[0-9A-F]{12}", options: .regularExpression)
    let id = try #require(found)
    return (viewer, String(connect[id]))
}

@MainActor @Test func vncScreenThatGoesQuietEndsInsteadOfConnectingForever() async throws {
    _ = NSApplication.shared
    let viewer = BrowserBoxViewer()
    viewer.evaluateJS = { _ in }
    viewer.vncOpenTimeout = .milliseconds(100)
    viewer.show(path: vncGoodTicket, control: false, connection: URL(string: "http://127.0.0.1:49152")!, transport: .vnc)
    #expect(viewer.link == .opening(control: false))
    let deadline = Date().addingTimeInterval(5)
    while Date() < deadline, viewer.link == .opening(control: false) {
        try await Task.sleep(for: .milliseconds(15))
    }
    // `.ended` is what the model's next read opens again.
    #expect(viewer.link == .ended("The screen did not answer in time."))
    viewer.disconnect()
}

@MainActor @Test func tryAgainKeepsAVNCScreenThatConnectsBeforeTheNewTicket() throws {
    _ = NSApplication.shared
    let (viewer, attempt) = try openingVNCViewer(control: false)
    let retry = viewer.opening(control: false)
    #expect(viewer.openRequest == retry)
    viewer.received(["event": "connect", "control": false, "attempt": attempt])
    #expect(viewer.link == .watching)
    #expect(viewer.openRequest == nil) // The ticket on its way is dropped, so it cannot replace the live screen.

    // Taking over is another screen: late events from the watching one are ignored.
    viewer.opening(control: true)
    viewer.received(["event": "connect", "control": false, "attempt": attempt])
    #expect(viewer.link == .opening(control: true))
    viewer.disconnect()
}

@MainActor @Test func tryAgainOutlivesTheVNCScreenItReplaces() throws {
    _ = NSApplication.shared
    let (viewer, attempt) = try openingVNCViewer(control: false)
    let retry = viewer.opening(control: false)
    viewer.received(["event": "disconnect", "attempt": attempt])
    #expect(viewer.link == .opening(control: false))
    #expect(viewer.openRequest == retry)
    viewer.disconnect()
}

@MainActor @Test func aFailedRetryIsNotReplacedByTheOldVNCScreen() throws {
    _ = NSApplication.shared
    let late: [[String: Any]] = [
        ["event": "connect", "control": false], ["event": "disconnect"], ["event": "error", "detail": "late"],
    ]
    for event in late {
        let (viewer, attempt) = try openingVNCViewer(control: false)
        var scripts: [String] = []
        viewer.evaluateJS = { scripts.append($0) }
        viewer.opening(control: false)
        viewer.failed("No ticket.")
        #expect(scripts.contains { $0.contains("swarmBox.disconnect()") })
        viewer.received(event.merging(["attempt": attempt]) { $1 })
        #expect(viewer.link == .ended("No ticket."))
        viewer.disconnect()
    }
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

// MARK: - 7. Review-70 Regression Tests (Concerns #1-#9)

@MainActor @Test func pausedH264ConnectDoesNotTimeoutUntilUnpaused() async throws {
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let client = BrowserBoxH264Client()
    client.firstFrameTimeout = .milliseconds(60)
    client.makeSocket = { req in
        let mock = MockH264Socket(request: req)
        socketBox.withLock { $0 = mock }
        return mock
    }

    var fallbackCount = 0
    client.onFallbackRequired = { _ in fallbackCount += 1 }

    // 1. Connecting paused must NOT arm firstFrameTimerTask
    client.connect(
        path: h264GoodTicket,
        control: false,
        connection: URL(string: "http://127.0.0.1:49152")!,
        paused: true
    )
    try await Task.sleep(for: .milliseconds(140))
    #expect(fallbackCount == 0)
    #expect(client.isPaused)

    // 2. Transitioning paused -> unpaused before first frame arms the timeout
    client.sendPause(false)
    let deadline = Date().addingTimeInterval(2)
    while Date() < deadline && fallbackCount == 0 {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(fallbackCount == 1)

    // 3. Calling sendPause(true) on an unpaused connect cancels firstFrameTimerTask before it fires
    fallbackCount = 0
    client.firstFrameTimeout = .milliseconds(120)
    client.connect(
        path: h264GoodTicket,
        control: false,
        connection: URL(string: "http://127.0.0.1:49152")!,
        paused: false
    )
    client.sendPause(true)
    try await Task.sleep(for: .milliseconds(220))
    #expect(fallbackCount == 0)
    client.disconnect()
}

@MainActor @Test func rendererBridgeNotReadyMarksAwaitingKeyframeAndDoesNotCountAsFirstFrame() async throws {
    _ = NSApplication.shared
    let converter = H264AnnexBConverter()
    let idrSample = try #require(try converter.convert(BrowserBoxH264Wire.VideoAU(
        ptsMicros: 1_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let pSample = try #require(try converter.convert(BrowserBoxH264Wire.VideoAU(
        ptsMicros: 2_000, flags: 0x00, width: 1280, height: 800,
        annexB: annexB4([validPSlice])
    )))

    let mockRenderer = MockVideoRenderer()
    let bridge = BrowserBoxNativeView.RendererBridge(renderer: mockRenderer)

    // When isReadyForMoreMediaData == false: must set awaitingKeyframe and return .needsKeyframe without enqueueing
    mockRenderer.isReadyForMoreMediaData = false
    #expect(bridge.enqueue(idrSample) == .needsKeyframe)
    #expect(bridge.isAwaitingKeyframe)
    #expect(mockRenderer.enqueuedCount == 0)

    // Subsequent P-frame while awaitingKeyframe is dropped cleanly even once ready
    mockRenderer.isReadyForMoreMediaData = true
    #expect(bridge.enqueue(pSample) == .droppedAwaitingKeyframe)
    #expect(bridge.isAwaitingKeyframe)
    #expect(mockRenderer.enqueuedCount == 0)

    // Fresh IDR recovers cleanly
    #expect(bridge.enqueue(idrSample) == .enqueued(recovered: true))
    #expect(!bridge.isAwaitingKeyframe)
    #expect(mockRenderer.enqueuedCount == 1)

    // End-to-end via BrowserBoxViewer: a dropped initial IDR must NOT transition link out of .opening
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let endToEndRenderer = MockVideoRenderer()
    endToEndRenderer.isReadyForMoreMediaData = false
    let viewer = BrowserBoxViewer()
    viewer.makeNativeView = { BrowserBoxNativeView(frame: .zero, renderer: endToEndRenderer) }
    viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(5)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    viewer.show(path: h264GoodTicket, control: false, connection: URL(string: "http://127.0.0.1:49152")!, transport: .h264)
    let mockSocket = try #require(socketBox.withLock { $0 })
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 10_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))

    // Wait for keyframeRequest caused by .needsKeyframe
    let reqDeadline = Date().addingTimeInterval(2)
    while Date() < reqDeadline && mockSocket.sentFrames.isEmpty {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(viewer.link == .opening(control: false))
    #expect(endToEndRenderer.enqueuedCount == 0)

    // Once ready, fresh IDR transitions cleanly to .watching
    endToEndRenderer.isReadyForMoreMediaData = true
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 20_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let watchDeadline = Date().addingTimeInterval(2)
    while Date() < watchDeadline && viewer.link != .watching {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(viewer.link == .watching)
    #expect(endToEndRenderer.enqueuedCount == 1)
    viewer.disconnect()
}

@MainActor @Test func viewerOpeningDisconnectsSupersededH264AndFlushesReusedNativeView() async throws {
    _ = NSApplication.shared
    let sockets = OSAllocatedUnfairLock<[MockH264Socket]>(initialState: [])
    let mockRenderer = MockVideoRenderer()

    let viewer = BrowserBoxViewer()
    viewer.readPasteboard = { (nil, 0) }
    viewer.writePasteboard = { _ in 0 }
    viewer.makeNativeView = { BrowserBoxNativeView(frame: .zero, renderer: mockRenderer) }
    viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(10)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            sockets.withLock { $0.append(mock) }
            return mock
        }
        return client
    }

    viewer.show(path: h264GoodTicket, control: false, connection: URL(string: "http://127.0.0.1:49152")!, transport: .h264)
    let firstSocket = try #require(sockets.withLock { $0.first })
    let flushesBeforeReuse = mockRenderer.flushCount

    // opening(control:) immediately disconnects the active H.264 socket
    viewer.opening(control: true)
    #expect(firstSocket.cancelled)
    #expect(viewer.link == .opening(control: true))

    // Reusing existing _nativeView in showH264 flushes stale renderer state
    viewer.show(path: h264GoodTicket, control: true, connection: URL(string: "http://127.0.0.1:49152")!, transport: .h264)
    #expect(mockRenderer.flushCount == flushesBeforeReuse + 1)
    viewer.disconnect()
}

@MainActor @Test func routineFlushDoesNotCountAsFailureAndRecoveryResetsCounter() async throws {
    _ = NSApplication.shared
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let mockRenderer = MockVideoRenderer()

    let viewer = BrowserBoxViewer()
    viewer.readPasteboard = { (nil, 0) }
    viewer.writePasteboard = { _ in 0 }
    viewer.makeNativeView = { BrowserBoxNativeView(frame: .zero, renderer: mockRenderer) }
    viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(10)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    viewer.show(path: h264GoodTicket, control: false, connection: URL(string: "http://127.0.0.1:49152")!, transport: .h264)
    let mockSocket = try #require(socketBox.withLock { $0 })
    let nativeView = try #require(viewer.activeScreenView as? BrowserBoxNativeView)

    // Establish active watching stream
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 10_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let watchDeadline = Date().addingTimeInterval(2)
    while Date() < watchDeadline && viewer.link != .watching {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(viewer.link == .watching)

    // Repeated routine flush notifications (sleep/wake, GPU switch) must NEVER increment failures or trigger VNC fallback
    for _ in 0..<5 {
        nativeView.handleFlushRequiredNotification()
    }
    #expect(viewer.consecutiveDecodeFailures == 0)
    #expect(viewer.transport == .h264)

    // Recover from the flush first with a clean IDR
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 20_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let idrDeadline = Date().addingTimeInterval(2)
    while Date() < idrDeadline && mockRenderer.enqueuedCount < 2 {
        try await Task.sleep(for: .milliseconds(15))
    }

    // Single failed frame: enqueue sees .decodeFailed AND didFailToDecodeNotification fires -> counts ONCE (deduplicated)
    mockRenderer.failOnNextEnqueue = true
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 30_000, flags: 0x00, width: 1280, height: 800,
        annexB: annexB4([validPSlice])
    )))
    let failDeadline = Date().addingTimeInterval(2)
    while Date() < failDeadline && viewer.consecutiveDecodeFailures < 1 {
        try await Task.sleep(for: .milliseconds(15))
    }
    nativeView.handleDecodeFailureNotification() // Duplicate notification for same failed frame
    #expect(viewer.consecutiveDecodeFailures == 1)
    // One bad frame is not a broken decoder: a later network fallback must not turn H.264 off for good.
    #expect(!viewer.h264DecoderFailed)
    #expect(viewer.transport == .h264)

    // Recovery keyframe enqueues cleanly -> resets consecutiveDecodeFailures back to 0!
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 40_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let recDeadline = Date().addingTimeInterval(2)
    while Date() < recDeadline && viewer.consecutiveDecodeFailures != 0 {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(viewer.consecutiveDecodeFailures == 0)
    #expect(viewer.transport == .h264)

    viewer.disconnect()
}

@MainActor @Test func h264FallbackWhileHiddenControlClosesCleanlyWithoutWedgingInOpening() async throws {
    _ = NSApplication.shared
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let mockRenderer = MockVideoRenderer()

    let (c, _) = makeMockClient { request -> (Int, Any) in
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
    model.viewer.readPasteboard = { (nil, 0) }
    model.viewer.writePasteboard = { _ in 0 }
    model.viewer.makeNativeView = { BrowserBoxNativeView(frame: .zero, renderer: mockRenderer) }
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

    // Open a live H.264 control session
    model.attach()
    await model.refresh()
    await model.open(control: true)
    let mockSocket = try #require(socketBox.withLock { $0 })
    mockSocket.enqueueServerMessage(.meta(.init(width: 1280, height: 800, fps: 60, codec: "h264", control: true)))
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 10_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let ctrlDeadline = Date().addingTimeInterval(2)
    while Date() < ctrlDeadline && model.viewer.link != .controlling {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(model.viewer.link == .controlling)

    // Hide the view (now hidden == true, link stays .controlling while paused)
    model.detach()
    #expect(model.hidden)

    // Trigger H.264 fallback while hidden with control == true (e.g. 3 decode failures or fallback callback)
    model.viewer.h264Client?.onFallbackRequired?("Simulated fallback while hidden")

    // Must close cleanly (.idle) with _nativeView unmounted — NEVER wedged in .opening!
    #expect(model.h264FallbackTriggered)
    #expect(model.viewer.link == .idle)
    #expect(model.viewer.activeScreenView == nil)
    model.close()
}

@Test func ptsMicrosClampsUInt64MaxAndMalformedServerClipboardIsNonFatal() throws {
    // 1. UInt64.max ptsMicros clamps safely to Int64.max without trapping
    let converter = H264AnnexBConverter()
    let sample = try #require(try converter.convert(BrowserBoxH264Wire.VideoAU(
        ptsMicros: UInt64.max,
        flags: 0x01,
        width: 1280,
        height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let pts = CMSampleBufferGetPresentationTimeStamp(sample.sampleBuffer)
    #expect(pts.value == Int64.max)
    #expect(pts.timescale == 1_000_000)

    // 2. Non-UTF-8 server clipboard frame decodes lossily without throwing or aborting following video frames
    let badClipboardFrame = BrowserBoxH264Wire.encodeFrame(
        type: BrowserBoxH264Wire.FrameType.serverClipboard.rawValue,
        payload: Data([0xFF, 0xFE, 0x41, 0x80])
    )
    let followUpPong = BrowserBoxH264Wire.encode(.pong(99))
    var chunk = Data()
    chunk.append(badClipboardFrame)
    chunk.append(followUpPong)

    var decoder = BrowserBoxH264Wire.FrameDecoder()
    let messages = try decoder.decodeServerMessages(chunk)
    #expect(messages.count == 2)
    if case .clipboard(let text) = messages[0] {
        #expect(text.contains("A"))
    } else {
        Issue.record("Expected lossily decoded clipboard message, got \(messages[0])")
    }
    #expect(messages[1] == .pong(99))

    // 3. Oversized server clipboard payload is capped at maxClipboardBytes (512 KiB)
    let oversizedPayload = Data(repeating: 0x61, count: BrowserBoxH264Wire.maxClipboardBytes + 1024)
    let decoded = try BrowserBoxH264Wire.decodeServer(
        type: BrowserBoxH264Wire.FrameType.serverClipboard.rawValue,
        payload: oversizedPayload
    )
    if case .clipboard(let text) = decoded {
        #expect(text.utf8.count == BrowserBoxH264Wire.maxClipboardBytes)
    } else {
        Issue.record("Expected capped clipboard message")
    }
}

@Test func socketRequestBracketsIPv6LiteralsAndNormalizesDefaultPorts() throws {
    let ipv6Loopback = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "http://[::1]:49152")!))
    #expect(ipv6Loopback.url?.absoluteString == "ws://[::1]:49152" + h264GoodTicket)
    #expect(ipv6Loopback.value(forHTTPHeaderField: "Host") == "[::1]:49152")
    #expect(ipv6Loopback.value(forHTTPHeaderField: "Origin") == "http://[::1]:49152")

    let ipv6DefaultHTTP = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "http://[::1]:80")!))
    #expect(ipv6DefaultHTTP.value(forHTTPHeaderField: "Host") == "[::1]")
    #expect(ipv6DefaultHTTP.value(forHTTPHeaderField: "Origin") == "http://[::1]")

    let ipv6DefaultHTTPS = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://[::1]:443")!))
    #expect(ipv6DefaultHTTPS.value(forHTTPHeaderField: "Host") == "[::1]")
    #expect(ipv6DefaultHTTPS.value(forHTTPHeaderField: "Origin") == "https://[::1]")

    let ipv4DefaultLoopback = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "http://127.0.0.1:80")!))
    #expect(ipv4DefaultLoopback.value(forHTTPHeaderField: "Host") == "127.0.0.1")
    #expect(ipv4DefaultLoopback.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1")

    let remoteDefaultHTTPS = try #require(BrowserBox.socketRequest(path: h264GoodTicket, base: URL(string: "https://box.tail1234.ts.net:443")!))
    #expect(remoteDefaultHTTPS.value(forHTTPHeaderField: "Host") == "box.tail1234.ts.net")
    #expect(remoteDefaultHTTPS.value(forHTTPHeaderField: "Origin") == "https://box.tail1234.ts.net")
}

@MainActor @Test func overlappingLeftAndRightShiftReleasesTrackedKeysymCleanly() async throws {
    _ = NSApplication.shared

    // 1. Pure mapper test: left Shift pressed, right Shift final release -> emits shiftLeft UP
    let release = X11KeysymMapper.modifierTransitions(
        previous: [.shift],
        current: [],
        keyCode: 0x3C, // Right Shift keyCode
        pressedModifiers: [X11KeysymMapper.shiftLeft]
    )
    #expect(release == [.init(keysym: X11KeysymMapper.shiftLeft, down: false)])

    // 2. End-to-end BrowserBoxNativeView.flagsChanged test
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let mockRenderer = MockVideoRenderer()
    let viewer = BrowserBoxViewer()
    viewer.readPasteboard = { (nil, 0) }
    viewer.writePasteboard = { _ in 0 }
    viewer.makeNativeView = { BrowserBoxNativeView(frame: .zero, renderer: mockRenderer) }
    viewer.makeH264Client = {
        let client = BrowserBoxH264Client()
        client.firstFrameTimeout = .seconds(10)
        client.makeSocket = { req in
            let mock = MockH264Socket(request: req)
            socketBox.withLock { $0 = mock }
            return mock
        }
        return client
    }

    viewer.show(path: h264GoodTicket, control: true, connection: URL(string: "http://127.0.0.1:49152")!, transport: .h264)
    let mockSocket = try #require(socketBox.withLock { $0 })
    let nativeView = try #require(viewer.activeScreenView as? BrowserBoxNativeView)
    mockSocket.enqueueServerMessage(.meta(.init(width: 1280, height: 800, fps: 60, codec: "h264", control: true)))
    mockSocket.enqueueServerMessage(.videoAU(.init(
        ptsMicros: 10_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    )))
    let ctrlDeadline = Date().addingTimeInterval(5)
    while Date() < ctrlDeadline && viewer.link != .controlling {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(viewer.link == .controlling)

    let leftShiftDown = try #require(NSEvent.keyEvent(
        with: .flagsChanged, location: .zero, modifierFlags: [.shift], timestamp: 0, windowNumber: 0,
        context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: 0x38
    ))
    let rightShiftDown = try #require(NSEvent.keyEvent(
        with: .flagsChanged, location: .zero, modifierFlags: [.shift], timestamp: 0, windowNumber: 0,
        context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: 0x3C
    ))
    let leftShiftUp = try #require(NSEvent.keyEvent(
        with: .flagsChanged, location: .zero, modifierFlags: [.shift], timestamp: 0, windowNumber: 0,
        context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: 0x38
    ))
    let rightShiftUp = try #require(NSEvent.keyEvent(
        with: .flagsChanged, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
        context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: 0x3C
    ))

    nativeView.flagsChanged(with: leftShiftDown)
    nativeView.flagsChanged(with: rightShiftDown)
    nativeView.flagsChanged(with: leftShiftUp)
    nativeView.flagsChanged(with: rightShiftUp)

    let sendDeadline = Date().addingTimeInterval(2)
    var sentKeys: [BrowserBoxH264Wire.ClientMessage] = []
    while Date() < sendDeadline {
        sentKeys = mockSocket.sentFrames.compactMap { data -> BrowserBoxH264Wire.ClientMessage? in
            var dec = BrowserBoxH264Wire.FrameDecoder()
            guard let raw = try? dec.append(data).first,
                  let msg = try? BrowserBoxH264Wire.decodeClient(type: raw.type, payload: raw.payload),
                  case .key = msg else { return nil }
            return msg
        }
        if sentKeys.count >= 2 { break }
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(sentKeys == [
        .key(down: true, keysym: X11KeysymMapper.shiftLeft),
        .key(down: false, keysym: X11KeysymMapper.shiftLeft)
    ])
    viewer.disconnect()
}

@MainActor @Test func annexBStripsTrailingZerosAndConverterCommitsAtomicallyAndSendErrorClosesSocket() async throws {
    // 1. splitAnnexBNALUs strips trailing_zero_8bits before 4+ zero-byte start codes (00 00 00 00 01)
    var streamWithTrailingZeros = Data()
    streamWithTrailingZeros.append(contentsOf: [0x00, 0x00, 0x00, 0x01])
    streamWithTrailingZeros.append(validSPS)
    streamWithTrailingZeros.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x01]) // 1 trailing_zero_8bits + 4-byte start code
    streamWithTrailingZeros.append(validPPS)
    streamWithTrailingZeros.append(contentsOf: [0x00, 0x00, 0x00, 0x00, 0x00, 0x01]) // 2 trailing_zero_8bits + 4-byte start code
    streamWithTrailingZeros.append(validIDRSlice)

    let nalus = H264AnnexBConverter.splitAnnexBNALUs(streamWithTrailingZeros)
    #expect(nalus == [validSPS, validPPS, validIDRSlice])

    // 2. H264AnnexBConverter only commits lastSPS/lastPPS AFTER makeFormatDescription succeeds
    let converter = H264AnnexBConverter()
    _ = try converter.convert(BrowserBoxH264Wire.VideoAU(
        ptsMicros: 1_000, flags: 0x01, width: 1280, height: 800,
        annexB: annexB4([validSPS, validPPS, validIDRSlice])
    ))
    #expect(converter.lastSPS == validSPS)
    #expect(converter.lastPPS == validPPS)

    let corruptSPS = Data([0x67]) // Too short -> CMVideoFormatDescriptionCreateFromH264ParameterSets fails
    #expect(throws: Error.self) {
        _ = try converter.convert(BrowserBoxH264Wire.VideoAU(
            ptsMicros: 2_000, flags: 0x01, width: 1280, height: 800,
            annexB: annexB4([corruptSPS, validPPS, validIDRSlice])
        ))
    }
    #expect(converter.lastSPS == validSPS)
    #expect(converter.lastPPS == validPPS)

    // 3. sendTask error closes the socket and triggers fallback/disconnect cleanly
    let socketBox = OSAllocatedUnfairLock<MockH264Socket?>(initialState: nil)
    let client = BrowserBoxH264Client()
    client.firstFrameTimeout = .seconds(10)
    client.makeSocket = { req in
        let mock = MockH264Socket(request: req)
        mock.sendError = URLError(.networkConnectionLost)
        socketBox.withLock { $0 = mock }
        return mock
    }

    var fallbackReason: String?
    client.onFallbackRequired = { reason in fallbackReason = reason }

    client.connect(
        path: h264GoodTicket,
        control: false,
        connection: URL(string: "http://127.0.0.1:49152")!,
        paused: false
    )
    client.sendKeyframeRequest()

    let deadline = Date().addingTimeInterval(2)
    while Date() < deadline && fallbackReason == nil {
        try await Task.sleep(for: .milliseconds(15))
    }
    #expect(fallbackReason != nil)
    #expect(socketBox.withLock { $0?.cancelled } == true)
    client.disconnect()
}
