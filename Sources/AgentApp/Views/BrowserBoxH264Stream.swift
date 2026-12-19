import AppKit
import CoreMedia
import Foundation
import os

// MARK: - Binary Wire Protocol

/// Exact binary wire framing for Browser Box H.264 streaming over `/desktop/session/{ticket}`.
///
/// Frame envelope: `[u8 type][u32be payload_len][payload]`.
enum BrowserBoxH264Wire {
    static let headerLength = 5
    static let videoAUHeaderLength = 13
    static let maxPayloadLength = 16 * 1024 * 1024
    static let maxClipboardBytes = 512 * 1024

    enum FrameType: UInt8, Sendable {
        // Server -> Client
        case videoAU = 0x01
        case serverClipboard = 0x02
        case meta = 0x03
        case pong = 0x04

        // Client -> Server
        case pause = 0x10
        case keyframeRequest = 0x11
        case ping = 0x12
        case pointer = 0x20
        case key = 0x21
        case clientClipboard = 0x22
    }

    enum PointerButton {
        static let left: UInt8 = 1 << 0
        static let middle: UInt8 = 1 << 1
        static let right: UInt8 = 1 << 2
        static let wheelUp: UInt8 = 1 << 3
        static let wheelDown: UInt8 = 1 << 4
        static let wheelLeft: UInt8 = 1 << 5
        static let wheelRight: UInt8 = 1 << 6
    }

    struct VideoAU: Equatable, Sendable {
        let ptsMicros: UInt64
        let flags: UInt8
        let width: UInt16
        let height: UInt16
        let annexB: Data

        var isKeyframe: Bool { (flags & 0x01) != 0 }
    }

    struct StreamMeta: Codable, Equatable, Sendable {
        let width: Int
        let height: Int
        let fps: Int
        let codec: String
        let control: Bool

        private enum CodingKeys: String, CodingKey {
            case width, height, fps, codec, control
        }

        init(width: Int, height: Int, fps: Int, codec: String, control: Bool) {
            self.width = width
            self.height = height
            self.fps = fps
            self.codec = codec
            self.control = control
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            width = try c.decode(Int.self, forKey: .width)
            height = try c.decode(Int.self, forKey: .height)
            if let intFPS = try? c.decode(Int.self, forKey: .fps) {
                fps = intFPS
            } else {
                fps = Int((try c.decode(Double.self, forKey: .fps)).rounded())
            }
            codec = try c.decode(String.self, forKey: .codec)
            control = try c.decode(Bool.self, forKey: .control)
        }
    }

    enum ServerMessage: Equatable, Sendable {
        case videoAU(VideoAU)
        case clipboard(String)
        case meta(StreamMeta)
        case pong(UInt64)
        case unknown(type: UInt8, payload: Data)
    }

    enum ClientMessage: Equatable, Sendable {
        case pause(Bool)
        case keyframeRequest
        case ping(UInt64)
        case pointer(x: UInt16, y: UInt16, buttonMask: UInt8)
        case key(down: Bool, keysym: UInt32)
        case clipboard(String)
    }

    enum WireError: Error, Equatable, Sendable {
        case payloadTooLarge(UInt32)
        case truncatedPayload(type: UInt8, expected: Int, actual: Int)
        case invalidPayloadLength(type: UInt8, expected: Int, actual: Int)
        case invalidUTF8(type: UInt8)
        case invalidJSON(String)
    }

    struct RawFrame: Equatable, Sendable {
        let type: UInt8
        let payload: Data
    }

    /// Reassembles length-prefixed frames across arbitrary WebSocket message boundaries
    /// (1:1 frames, split frames across chunks, or multiple concatenated frames in one chunk).
    struct FrameDecoder: Sendable {
        let maxPayloadLength: Int
        private var buffer = Data()

        init(maxPayloadLength: Int = BrowserBoxH264Wire.maxPayloadLength) {
            self.maxPayloadLength = maxPayloadLength
        }

        var bufferedByteCount: Int { buffer.count }

        mutating func reset() {
            buffer.removeAll(keepingCapacity: false)
        }

        mutating func append(_ chunk: Data) throws -> [RawFrame] {
            if !chunk.isEmpty {
                buffer.append(chunk)
            }
            var frames: [RawFrame] = []
            var offset = 0
            let totalBytes = buffer.count

            while totalBytes - offset >= BrowserBoxH264Wire.headerLength {
                let type = buffer[buffer.startIndex + offset]
                let payloadLen = BrowserBoxH264Wire.readUInt32BE(buffer, at: offset + 1)
                guard Int(payloadLen) <= maxPayloadLength else {
                    buffer.removeAll(keepingCapacity: false)
                    throw WireError.payloadTooLarge(payloadLen)
                }
                let frameSize = BrowserBoxH264Wire.headerLength + Int(payloadLen)
                guard totalBytes - offset >= frameSize else { break }

                let payloadStart = buffer.startIndex + offset + BrowserBoxH264Wire.headerLength
                let payloadEnd = payloadStart + Int(payloadLen)
                frames.append(RawFrame(type: type, payload: Data(buffer[payloadStart..<payloadEnd])))
                offset += frameSize
            }

            if offset > 0 {
                if offset == totalBytes {
                    buffer.removeAll(keepingCapacity: true)
                } else {
                    buffer = Data(buffer[(buffer.startIndex + offset)...])
                }
            }
            return frames
        }

        mutating func decodeServerMessages(_ chunk: Data) throws -> [ServerMessage] {
            try append(chunk).map { try BrowserBoxH264Wire.decodeServer(type: $0.type, payload: $0.payload) }
        }
    }

    static func encodeFrame(type: UInt8, payload: Data) -> Data {
        var out = Data(capacity: headerLength + payload.count)
        out.append(type)
        appendUInt32BE(UInt32(payload.count), to: &out)
        out.append(payload)
        return out
    }

    static func encode(_ message: ClientMessage) -> Data {
        switch message {
        case .pause(let paused):
            return encodeFrame(type: FrameType.pause.rawValue, payload: Data([paused ? 1 : 0]))
        case .keyframeRequest:
            return encodeFrame(type: FrameType.keyframeRequest.rawValue, payload: Data())
        case .ping(let ts):
            var payload = Data(capacity: 8)
            appendUInt64BE(ts, to: &payload)
            return encodeFrame(type: FrameType.ping.rawValue, payload: payload)
        case .pointer(let x, let y, let buttonMask):
            var payload = Data(capacity: 5)
            appendUInt16BE(x, to: &payload)
            appendUInt16BE(y, to: &payload)
            payload.append(buttonMask)
            return encodeFrame(type: FrameType.pointer.rawValue, payload: payload)
        case .key(let down, let keysym):
            var payload = Data(capacity: 5)
            payload.append(down ? 1 : 0)
            appendUInt32BE(keysym, to: &payload)
            return encodeFrame(type: FrameType.key.rawValue, payload: payload)
        case .clipboard(let text):
            return encodeFrame(type: FrameType.clientClipboard.rawValue, payload: capUTF8(text, maxBytes: maxClipboardBytes))
        }
    }

    static func encode(_ message: ServerMessage) -> Data {
        switch message {
        case .videoAU(let au):
            var payload = Data(capacity: videoAUHeaderLength + au.annexB.count)
            appendUInt64BE(au.ptsMicros, to: &payload)
            payload.append(au.flags)
            appendUInt16BE(au.width, to: &payload)
            appendUInt16BE(au.height, to: &payload)
            payload.append(au.annexB)
            return encodeFrame(type: FrameType.videoAU.rawValue, payload: payload)
        case .clipboard(let text):
            return encodeFrame(type: FrameType.serverClipboard.rawValue, payload: capUTF8(text, maxBytes: maxClipboardBytes))
        case .meta(let meta):
            let payload = (try? JSONEncoder().encode(meta)) ?? Data("{}".utf8)
            return encodeFrame(type: FrameType.meta.rawValue, payload: payload)
        case .pong(let ts):
            var payload = Data(capacity: 8)
            appendUInt64BE(ts, to: &payload)
            return encodeFrame(type: FrameType.pong.rawValue, payload: payload)
        case .unknown(let type, let payload):
            return encodeFrame(type: type, payload: payload)
        }
    }

    static func decodeServer(type: UInt8, payload: Data) throws -> ServerMessage {
        switch type {
        case FrameType.videoAU.rawValue:
            guard payload.count >= videoAUHeaderLength else {
                throw WireError.truncatedPayload(type: type, expected: videoAUHeaderLength, actual: payload.count)
            }
            let pts = readUInt64BE(payload, at: 0)
            let flags = payload[payload.startIndex + 8]
            let width = readUInt16BE(payload, at: 9)
            let height = readUInt16BE(payload, at: 11)
            let annexB = Data(payload[(payload.startIndex + videoAUHeaderLength)...])
            return .videoAU(VideoAU(ptsMicros: pts, flags: flags, width: width, height: height, annexB: annexB))

        case FrameType.serverClipboard.rawValue:
            let bounded = payload.count > maxClipboardBytes ? payload.prefix(maxClipboardBytes) : payload
            return .clipboard(String(decoding: bounded, as: UTF8.self))

        case FrameType.meta.rawValue:
            do {
                let meta = try JSONDecoder().decode(StreamMeta.self, from: payload)
                return .meta(meta)
            } catch {
                throw WireError.invalidJSON(error.localizedDescription)
            }

        case FrameType.pong.rawValue:
            guard payload.count == 8 else {
                throw WireError.invalidPayloadLength(type: type, expected: 8, actual: payload.count)
            }
            return .pong(readUInt64BE(payload, at: 0))

        default:
            return .unknown(type: type, payload: payload)
        }
    }

    static func decodeClient(type: UInt8, payload: Data) throws -> ClientMessage {
        switch type {
        case FrameType.pause.rawValue:
            guard payload.count == 1 else {
                throw WireError.invalidPayloadLength(type: type, expected: 1, actual: payload.count)
            }
            return .pause(payload[payload.startIndex] != 0)

        case FrameType.keyframeRequest.rawValue:
            guard payload.isEmpty else {
                throw WireError.invalidPayloadLength(type: type, expected: 0, actual: payload.count)
            }
            return .keyframeRequest

        case FrameType.ping.rawValue:
            guard payload.count == 8 else {
                throw WireError.invalidPayloadLength(type: type, expected: 8, actual: payload.count)
            }
            return .ping(readUInt64BE(payload, at: 0))

        case FrameType.pointer.rawValue:
            guard payload.count == 5 else {
                throw WireError.invalidPayloadLength(type: type, expected: 5, actual: payload.count)
            }
            let x = readUInt16BE(payload, at: 0)
            let y = readUInt16BE(payload, at: 2)
            let mask = payload[payload.startIndex + 4]
            return .pointer(x: x, y: y, buttonMask: mask)

        case FrameType.key.rawValue:
            guard payload.count == 5 else {
                throw WireError.invalidPayloadLength(type: type, expected: 5, actual: payload.count)
            }
            let down = payload[payload.startIndex] != 0
            let keysym = readUInt32BE(payload, at: 1)
            return .key(down: down, keysym: keysym)

        case FrameType.clientClipboard.rawValue:
            guard payload.count <= maxClipboardBytes else {
                throw WireError.payloadTooLarge(UInt32(payload.count))
            }
            guard let text = String(data: payload, encoding: .utf8) else {
                throw WireError.invalidUTF8(type: type)
            }
            return .clipboard(text)

        default:
            throw WireError.invalidPayloadLength(type: type, expected: 0, actual: payload.count)
        }
    }

    /// Encodes `text` as UTF-8, truncating on a Unicode scalar boundary so it never exceeds `maxBytes`.
    static func capUTF8(_ text: String, maxBytes: Int = maxClipboardBytes) -> Data {
        let utf8 = text.utf8
        if utf8.count <= maxBytes { return Data(utf8) }
        var out = Data(capacity: maxBytes)
        for scalar in text.unicodeScalars {
            let scalarUTF8 = scalar.utf8
            if out.count + scalarUTF8.count > maxBytes { break }
            out.append(contentsOf: scalarUTF8)
        }
        return out
    }

    private static func readUInt16BE(_ data: Data, at offset: Int) -> UInt16 {
        let i = data.startIndex + offset
        return (UInt16(data[i]) << 8) | UInt16(data[i + 1])
    }

    private static func readUInt32BE(_ data: Data, at offset: Int) -> UInt32 {
        let i = data.startIndex + offset
        return (UInt32(data[i]) << 24)
            | (UInt32(data[i + 1]) << 16)
            | (UInt32(data[i + 2]) << 8)
            | UInt32(data[i + 3])
    }

    private static func readUInt64BE(_ data: Data, at offset: Int) -> UInt64 {
        let hi = UInt64(readUInt32BE(data, at: offset))
        let lo = UInt64(readUInt32BE(data, at: offset + 4))
        return (hi << 32) | lo
    }

    private static func appendUInt16BE(_ value: UInt16, to data: inout Data) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }

    private static func appendUInt32BE(_ value: UInt32, to data: inout Data) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }

    private static func appendUInt64BE(_ value: UInt64, to data: inout Data) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }
}

// MARK: - H.264 Annex-B -> AVCC / CMSampleBuffer Converter

enum H264ConversionError: Error, Equatable, Sendable {
    case emptyParameterSet
    case formatDescriptionFailed(OSStatus)
    case blockBufferFailed(OSStatus)
    case sampleBufferFailed(OSStatus)
}

/// Sendable wrapper for handing a freshly built `CMSampleBuffer` directly to `AVSampleBufferVideoRenderer`.
final class BrowserBoxH264Sample: @unchecked Sendable {
    let sampleBuffer: CMSampleBuffer
    let isKeyframe: Bool
    let width: Int
    let height: Int
    let ptsMicros: UInt64
    let formatChanged: Bool

    init(
        sampleBuffer: CMSampleBuffer,
        isKeyframe: Bool,
        width: Int,
        height: Int,
        ptsMicros: UInt64,
        formatChanged: Bool
    ) {
        self.sampleBuffer = sampleBuffer
        self.isKeyframe = isKeyframe
        self.width = width
        self.height = height
        self.ptsMicros = ptsMicros
        self.formatChanged = formatChanged
    }
}

/// Converts Annex-B H.264 access units (`00 00 00 01` / `00 00 01` start codes) into
/// 4-byte big-endian AVCC `CMSampleBuffer`s backed by cached VideoToolbox `CMVideoFormatDescription`s.
final class H264AnnexBConverter {
    private(set) var formatDescription: CMVideoFormatDescription?
    private(set) var lastSPS: Data?
    private(set) var lastPPS: Data?
    private(set) var hasDecodedKeyframe = false

    func reset(clearParameterSets: Bool = false) {
        hasDecodedKeyframe = false
        if clearParameterSets {
            formatDescription = nil
            lastSPS = nil
            lastPPS = nil
        }
    }

    /// Splits an Annex-B byte stream into raw NAL units (without start codes or preceding `trailing_zero_8bits`).
    static func splitAnnexBNALUs(_ data: Data) -> [Data] {
        guard !data.isEmpty else { return [] }
        return data.withUnsafeBytes { rawBuf -> [Data] in
            let bytes = rawBuf.bindMemory(to: UInt8.self)
            let count = bytes.count
            var startCodeStarts: [Int] = []
            var startCodeEnds: [Int] = []
            var i = 0
            while i < count {
                if bytes[i] == 0 {
                    let zeroStart = i
                    while i < count && bytes[i] == 0 {
                        i += 1
                    }
                    let zeroCount = i - zeroStart
                    if zeroCount >= 2 && i < count && bytes[i] == 1 {
                        // Consume the full run of zero bytes before 0x01 (3-byte 00 00 01,
                        // 4-byte 00 00 00 01, or 4+ zero-byte sequences carrying trailing_zero_8bits)
                        // so the preceding NALU never retains spurious trailing 0x00 bytes.
                        startCodeStarts.append(zeroStart)
                        startCodeEnds.append(i + 1)
                        i += 1
                    }
                } else {
                    i += 1
                }
            }

            guard !startCodeStarts.isEmpty else { return [] }
            var nalus: [Data] = []
            nalus.reserveCapacity(startCodeStarts.count)
            for idx in 0..<startCodeStarts.count {
                let naluStart = startCodeEnds[idx]
                let naluEnd = (idx + 1 < startCodeStarts.count) ? startCodeStarts[idx + 1] : count
                guard naluEnd > naluStart else { continue }
                nalus.append(Data(bytes[naluStart..<naluEnd]))
            }
            return nalus
        }
    }

    /// Packs raw slice NAL units into 4-byte big-endian length-prefixed AVCC bytes.
    static func avccData(fromSliceNALUs nalus: [Data]) -> Data {
        let total = nalus.reduce(0) { $0 + 4 + $1.count }
        var out = Data(capacity: total)
        for nalu in nalus {
            var lengthBE = UInt32(nalu.count).bigEndian
            withUnsafeBytes(of: &lengthBE) { out.append(contentsOf: $0) }
            out.append(nalu)
        }
        return out
    }

    static func makeFormatDescription(sps: Data, pps: Data) throws -> CMVideoFormatDescription {
        guard !sps.isEmpty, !pps.isEmpty else { throw H264ConversionError.emptyParameterSet }
        var desc: CMVideoFormatDescription?
        let status: OSStatus = sps.withUnsafeBytes { spsBuf in
            pps.withUnsafeBytes { ppsBuf in
                guard let spsPtr = spsBuf.bindMemory(to: UInt8.self).baseAddress,
                      let ppsPtr = ppsBuf.bindMemory(to: UInt8.self).baseAddress else {
                    return OSStatus(kCMFormatDescriptionError_InvalidParameter)
                }
                let pointers: [UnsafePointer<UInt8>] = [spsPtr, ppsPtr]
                let sizes: [Int] = [sps.count, pps.count]
                return pointers.withUnsafeBufferPointer { ptrBuf in
                    sizes.withUnsafeBufferPointer { sizeBuf in
                        CMVideoFormatDescriptionCreateFromH264ParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 2,
                            parameterSetPointers: ptrBuf.baseAddress!,
                            parameterSetSizes: sizeBuf.baseAddress!,
                            nalUnitHeaderLength: 4,
                            formatDescriptionOut: &desc
                        )
                    }
                }
            }
        }
        guard status == noErr, let desc else {
            throw H264ConversionError.formatDescriptionFailed(status)
        }
        return desc
    }

    func convert(_ au: BrowserBoxH264Wire.VideoAU) throws -> BrowserBoxH264Sample? {
        try convert(
            annexB: au.annexB,
            ptsMicros: au.ptsMicros,
            isKeyframe: au.isKeyframe,
            width: Int(au.width),
            height: Int(au.height)
        )
    }

    func convert(
        annexB: Data,
        ptsMicros: UInt64,
        isKeyframe: Bool,
        width: Int = 0,
        height: Int = 0
    ) throws -> BrowserBoxH264Sample? {
        let nalus = Self.splitAnnexBNALUs(annexB)
        guard !nalus.isEmpty else { return nil }

        var newSPS: Data?
        var newPPS: Data?
        var slices: [Data] = []
        var sawIDR = false

        for nalu in nalus {
            guard let header = nalu.first else { continue }
            let nalType = header & 0x1F
            switch nalType {
            case 7:
                newSPS = nalu
            case 8:
                newPPS = nalu
            case 5:
                sawIDR = true
                slices.append(nalu)
            case 1...4:
                slices.append(nalu)
            default:
                // Skip AUD (9), SEI (6), filler (12), etc.
                break
            }
        }

        var formatChanged = false
        let candidateSPS = newSPS ?? lastSPS
        let candidatePPS = newPPS ?? lastPPS
        let paramsUpdated = (newSPS != nil && newSPS != lastSPS) || (newPPS != nil && newPPS != lastPPS)
        if let sps = candidateSPS, let pps = candidatePPS {
            if paramsUpdated || formatDescription == nil {
                formatDescription = try Self.makeFormatDescription(sps: sps, pps: pps)
                lastSPS = sps
                lastPPS = pps
                formatChanged = true
            }
        } else {
            if let newSPS { lastSPS = newSPS }
            if let newPPS { lastPPS = newPPS }
        }

        guard !slices.isEmpty, let formatDescription else { return nil }
        let effectiveKeyframe = isKeyframe || sawIDR
        guard hasDecodedKeyframe || effectiveKeyframe else { return nil }

        let avcc = Self.avccData(fromSliceNALUs: slices)
        var blockBuffer: CMBlockBuffer?
        let createStatus = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: avcc.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: avcc.count,
            flags: 0,
            blockBufferOut: &blockBuffer
        )
        guard createStatus == kCMBlockBufferNoErr, let blockBuffer else {
            throw H264ConversionError.blockBufferFailed(createStatus)
        }
        let assureStatus = CMBlockBufferAssureBlockMemory(blockBuffer)
        guard assureStatus == kCMBlockBufferNoErr else {
            throw H264ConversionError.blockBufferFailed(assureStatus)
        }
        let copyStatus: OSStatus = avcc.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return kCMBlockBufferNoErr }
            return CMBlockBufferReplaceDataBytes(
                with: base,
                blockBuffer: blockBuffer,
                offsetIntoDestination: 0,
                dataLength: avcc.count
            )
        }
        guard copyStatus == kCMBlockBufferNoErr else {
            throw H264ConversionError.blockBufferFailed(copyStatus)
        }

        let pts = CMTime(value: CMTimeValue(clamping: ptsMicros), timescale: 1_000_000)
        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: pts,
            decodeTimeStamp: .invalid
        )
        var sampleSize = avcc.count
        var sampleBuffer: CMSampleBuffer?
        let sampleStatus = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blockBuffer,
            formatDescription: formatDescription,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuffer
        )
        guard sampleStatus == noErr, let sampleBuffer else {
            throw H264ConversionError.sampleBufferFailed(sampleStatus)
        }

        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0,
           let rawDict = CFArrayGetValueAtIndex(attachments, 0) {
            let dict = unsafeBitCast(rawDict, to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_NotSync).toOpaque(),
                Unmanaged.passUnretained(effectiveKeyframe ? kCFBooleanFalse : kCFBooleanTrue).toOpaque()
            )
        }

        if effectiveKeyframe {
            hasDecodedKeyframe = true
        }

        let dims = CMVideoFormatDescriptionGetDimensions(formatDescription)
        let resolvedWidth = width > 0 ? width : Int(dims.width)
        let resolvedHeight = height > 0 ? height : Int(dims.height)
        return BrowserBoxH264Sample(
            sampleBuffer: sampleBuffer,
            isKeyframe: effectiveKeyframe,
            width: resolvedWidth,
            height: resolvedHeight,
            ptsMicros: ptsMicros,
            formatChanged: formatChanged
        )
    }
}

// MARK: - macOS NSEvent -> X11 Keysym Mapper

/// Pure, unit-testable mapper from macOS `NSEvent` keycodes, characters, and modifier flags to X11 keysyms.
enum X11KeysymMapper {
    // Modifier keysyms
    static let shiftLeft: UInt32 = 0xFFE1
    static let shiftRight: UInt32 = 0xFFE2
    static let controlLeft: UInt32 = 0xFFE3
    static let controlRight: UInt32 = 0xFFE4
    static let capsLock: UInt32 = 0xFFE5
    static let altLeft: UInt32 = 0xFFE9
    static let altRight: UInt32 = 0xFFEA
    static let superLeft: UInt32 = 0xFFEB
    static let superRight: UInt32 = 0xFFEC

    // Common control / navigation keysyms
    static let backSpace: UInt32 = 0xFF08
    static let tab: UInt32 = 0xFF09
    static let `return`: UInt32 = 0xFF0D
    static let escape: UInt32 = 0xFF1B
    static let home: UInt32 = 0xFF50
    static let left: UInt32 = 0xFF51
    static let up: UInt32 = 0xFF52
    static let right: UInt32 = 0xFF53
    static let down: UInt32 = 0xFF54
    static let pageUp: UInt32 = 0xFF55
    static let pageDown: UInt32 = 0xFF56
    static let end: UInt32 = 0xFF57
    static let insert: UInt32 = 0xFF63
    static let kpEnter: UInt32 = 0xFF8D
    static let delete: UInt32 = 0xFFFF

    static func keysym(for event: NSEvent) -> UInt32? {
        keysym(
            keyCode: event.keyCode,
            characters: event.characters,
            charactersIgnoringModifiers: event.charactersIgnoringModifiers,
            modifierFlags: event.modifierFlags
        )
    }

    static func keysym(
        keyCode: UInt16,
        characters: String?,
        charactersIgnoringModifiers: String?,
        modifierFlags: NSEvent.ModifierFlags
    ) -> UInt32? {
        if let special = specialKeysym(forKeyCode: keyCode) {
            return special
        }

        // Control or Command can turn `characters` into ASCII control codes (\x03 for Ctrl+C).
        // Use `charactersIgnoringModifiers` so X11 receives the actual letter keysym.
        let useUnmodified = modifierFlags.contains(.control) || modifierFlags.contains(.command)
        let primary = useUnmodified ? charactersIgnoringModifiers : characters
        let fallback = useUnmodified ? characters : charactersIgnoringModifiers

        if let primary, let sym = keysym(forCharacters: primary) {
            return sym
        }
        if let fallback, let sym = keysym(forCharacters: fallback) {
            return sym
        }
        return nil
    }

    static func specialKeysym(forKeyCode keyCode: UInt16) -> UInt32? {
        switch keyCode {
        case 0x24: return `return`     // Return
        case 0x4C: return kpEnter      // Keypad Enter
        case 0x30: return tab          // Tab
        case 0x33: return backSpace    // Backspace / Delete
        case 0x75: return delete       // Forward Delete
        case 0x35: return escape       // Escape
        case 0x7B: return left         // Left Arrow
        case 0x7E: return up           // Up Arrow
        case 0x7C: return right        // Right Arrow
        case 0x7D: return down         // Down Arrow
        case 0x73: return home         // Home
        case 0x77: return end          // End
        case 0x74: return pageUp       // Page Up
        case 0x79: return pageDown     // Page Down
        case 0x72: return insert       // Help / Insert
        case 0x7A: return 0xFFBE       // F1
        case 0x78: return 0xFFBF       // F2
        case 0x63: return 0xFFC0       // F3
        case 0x76: return 0xFFC1       // F4
        case 0x60: return 0xFFC2       // F5
        case 0x61: return 0xFFC3       // F6
        case 0x62: return 0xFFC4       // F7
        case 0x64: return 0xFFC5       // F8
        case 0x65: return 0xFFC6       // F9
        case 0x6D: return 0xFFC7       // F10
        case 0x67: return 0xFFC8       // F11
        case 0x6F: return 0xFFC9       // F12
        default: return nil
        }
    }

    static func modifierKeysym(forKeyCode keyCode: UInt16) -> UInt32? {
        switch keyCode {
        case 0x38: return shiftLeft
        case 0x3C: return shiftRight
        case 0x3B: return controlLeft
        case 0x3E: return controlRight
        case 0x3A: return altLeft
        case 0x3D: return altRight
        case 0x37: return superLeft
        case 0x36: return superRight
        case 0x39: return capsLock
        default: return nil
        }
    }

    struct ModifierTransition: Equatable, Sendable {
        let keysym: UInt32
        let down: Bool
    }

    /// Computes X11 modifier key transitions between `previous` and `current` `NSEvent.ModifierFlags`.
    /// When `pressedModifiers` is provided, releasing a modifier flag emits releases for whichever
    /// left/right keysym(s) of that pair are currently held, preventing stuck X11 modifiers on
    /// overlapping left/right presses.
    static func modifierTransitions(
        previous: NSEvent.ModifierFlags,
        current: NSEvent.ModifierFlags,
        keyCode: UInt16,
        pressedModifiers: Set<UInt32>? = nil
    ) -> [ModifierTransition] {
        let pairs: [(flag: NSEvent.ModifierFlags, leftCode: UInt16, rightCode: UInt16, leftSym: UInt32, rightSym: UInt32)] = [
            (.shift, 0x38, 0x3C, shiftLeft, shiftRight),
            (.control, 0x3B, 0x3E, controlLeft, controlRight),
            (.option, 0x3A, 0x3D, altLeft, altRight),
            (.command, 0x37, 0x36, superLeft, superRight)
        ]
        var transitions: [ModifierTransition] = []
        for pair in pairs {
            let wasDown = previous.contains(pair.flag)
            let isDown = current.contains(pair.flag)
            if wasDown != isDown {
                if isDown {
                    let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                    transitions.append(ModifierTransition(keysym: sym, down: true))
                } else if let pressedModifiers {
                    let heldForPair = [pair.leftSym, pair.rightSym].filter { pressedModifiers.contains($0) }
                    if !heldForPair.isEmpty {
                        for sym in heldForPair {
                            transitions.append(ModifierTransition(keysym: sym, down: false))
                        }
                    } else {
                        let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                        transitions.append(ModifierTransition(keysym: sym, down: false))
                    }
                } else {
                    let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                    transitions.append(ModifierTransition(keysym: sym, down: false))
                }
            }
        }
        return transitions
    }

    static func ctrlShortcutKeysym(forLetter letter: String) -> UInt32? {
        switch letter.lowercased() {
        case "a": return 0x0061
        case "c": return 0x0063
        case "v": return 0x0076
        case "x": return 0x0078
        default:
            guard let scalar = letter.lowercased().unicodeScalars.first,
                  scalar.value >= 0x20, scalar.value <= 0x7E else { return nil }
            return scalar.value
        }
    }

    static func keysym(forCharacters text: String) -> UInt32? {
        guard let scalar = text.unicodeScalars.first else { return nil }
        return keysym(forScalar: scalar)
    }

    static func keysym(forScalar scalar: Unicode.Scalar) -> UInt32? {
        let value = scalar.value
        switch value {
        case 0x0008, 0x007F: return backSpace
        case 0x0009: return tab
        case 0x000A, 0x000D: return `return`
        case 0x001B: return escape
        case 0x0020...0x007E: return value
        case 0x00A0...0x00FF: return value
        // AppKit NSEvent.SpecialKey Private Use Area mappings
        case 0xF700: return up
        case 0xF701: return down
        case 0xF702: return left
        case 0xF703: return right
        case 0xF704...0xF70F: return 0xFFBE + (value - 0xF704) // F1-F12
        case 0xF727: return insert
        case 0xF728: return delete
        case 0xF729: return home
        case 0xF72B: return end
        case 0xF72C: return pageUp
        case 0xF72D: return pageDown
        case 0xF700...0xF8FF: return nil // Other unmapped Apple PUA function keys
        case 0x0100...0x10FFFF: return 0x0100_0000 | value
        default: return nil
        }
    }
}

// MARK: - WebSocket Client

/// Abstraction over `URLSessionWebSocketTask` so the H.264 stream client is unit-testable without real sockets.
protocol BrowserBoxH264Socket: AnyObject, Sendable {
    func resume()
    func receive() async throws -> URLSessionWebSocketTask.Message
    func send(_ data: Data) async throws
    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?)
}

final class URLSessionBrowserBoxH264Socket: BrowserBoxH264Socket, @unchecked Sendable {
    private let task: URLSessionWebSocketTask

    init(task: URLSessionWebSocketTask) {
        self.task = task
        self.task.maximumMessageSize = BrowserBoxH264Wire.maxPayloadLength + BrowserBoxH264Wire.headerLength
    }

    func resume() { task.resume() }
    func receive() async throws -> URLSessionWebSocketTask.Message { try await task.receive() }
    func send(_ data: Data) async throws { try await task.send(.data(data)) }
    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        task.cancel(with: closeCode, reason: reason)
    }
}

/// Manages the native H.264 binary WebSocket connection to `/desktop/session/<ticket>`,
/// first-keyframe timeout + automatic VNC fallback signaling, and FIFO-ordered outbound input frames.
@MainActor final class BrowserBoxH264Client {
    static let defaultFirstFrameTimeout: Duration = .milliseconds(2500)
    static let defaultPingInterval: Duration = .seconds(20)

    private nonisolated static let sharedSession: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.waitsForConnectivity = false
        config.timeoutIntervalForRequest = 30
        return URLSession(configuration: config)
    }()

    var firstFrameTimeout: Duration = BrowserBoxH264Client.defaultFirstFrameTimeout
    var pingInterval: Duration = BrowserBoxH264Client.defaultPingInterval

    var makeSocket: @Sendable (URLRequest) -> any BrowserBoxH264Socket = { request in
        URLSessionBrowserBoxH264Socket(task: BrowserBoxH264Client.sharedSession.webSocketTask(with: request))
    }

    /// Invoked off the main actor as soon as each `CMSampleBuffer` is constructed, enabling zero-hop VideoToolbox enqueue.
    /// Returns `true` if the sample was accepted for rendering (counts as a delivered frame), or `false` if dropped/failed.
    var onSampleBuffer: (@Sendable (BrowserBoxH264Sample) -> Bool)?
    var onMeta: ((BrowserBoxH264Wire.StreamMeta) -> Void)?
    var onFirstFrame: ((_ control: Bool, _ width: Int, _ height: Int) -> Void)?
    var onClipboard: ((String) -> Void)?
    var onPong: ((UInt64) -> Void)?
    var onFallbackRequired: ((String) -> Void)?
    var onDisconnect: ((String?) -> Void)?

    private(set) var isConnected = false
    private(set) var isControl = false
    private(set) var isPaused = false
    private(set) var hasReceivedFirstFrame = false
    private(set) var videoWidth = 1280
    private(set) var videoHeight = 800

    private var generation: UInt64 = 0
    private var socket: (any BrowserBoxH264Socket)?
    private var receiveTask: Task<Void, Never>?
    private var sendTask: Task<Void, Never>?
    private var firstFrameTimerTask: Task<Void, Never>?
    private var pingTask: Task<Void, Never>?
    private var outboundContinuation: AsyncStream<Data>.Continuation?
    private var converterResetFlag: OSAllocatedUnfairLock<Bool>?

    deinit {
        receiveTask?.cancel()
        sendTask?.cancel()
        firstFrameTimerTask?.cancel()
        pingTask?.cancel()
        outboundContinuation?.finish()
        socket?.cancel(with: .goingAway, reason: nil)
    }

    func connect(path: String, control: Bool, connection: URL, paused: Bool = false) {
        teardown(incrementGeneration: true)
        let currentGen = generation
        isControl = control
        isPaused = paused
        hasReceivedFirstFrame = false
        isConnected = false

        guard let request = BrowserBox.socketRequest(path: path, base: connection) else {
            onFallbackRequired?("Invalid H.264 stream address.")
            return
        }

        let ws = makeSocket(request)
        socket = ws

        let resetFlag = OSAllocatedUnfairLock(initialState: false)
        converterResetFlag = resetFlag

        let (outboundStream, continuation) = AsyncStream<Data>.makeStream()
        outboundContinuation = continuation

        sendTask = Task.detached(priority: .userInitiated) { [weak self] in
            for await frame in outboundStream {
                if Task.isCancelled { break }
                do {
                    try await ws.send(frame)
                } catch {
                    if Task.isCancelled { break }
                    continuation.finish()
                    ws.cancel(with: .abnormalClosure, reason: nil)
                    await self?.handleSendFailed(
                        generation: currentGen,
                        errorDescription: error.localizedDescription
                    )
                    break
                }
            }
        }

        ws.resume()
        if paused {
            continuation.yield(BrowserBoxH264Wire.encode(.pause(true)))
        } else {
            armFirstFrameTimer(generation: currentGen)
        }

        let sampleHandler = onSampleBuffer
        let expectedControl = control

        receiveTask = Task.detached(priority: .userInitiated) { [weak self] in
            var decoder = BrowserBoxH264Wire.FrameDecoder()
            let converter = H264AnnexBConverter()
            var deliveredFirstFrame = false
            var requestedKeyframe = false
            var effectiveControl = expectedControl

            do {
                while !Task.isCancelled {
                    let message = try await ws.receive()
                    if Task.isCancelled { return }

                    switch message {
                    case .string:
                        if !deliveredFirstFrame {
                            await self?.triggerFallback(
                                generation: currentGen,
                                reason: "Server sent text WebSocket data instead of binary H.264 frames."
                            )
                            return
                        }
                    case .data(let chunk):
                        let serverMessages = try decoder.decodeServerMessages(chunk)
                        for msg in serverMessages {
                            if Task.isCancelled { return }
                            switch msg {
                            case .meta(let meta):
                                effectiveControl = meta.control
                                await self?.handleMeta(meta, generation: currentGen)

                            case .videoAU(let au):
                                let shouldReset = resetFlag.withLock { flag -> Bool in
                                    if flag { flag = false; return true }
                                    return false
                                }
                                if shouldReset {
                                    converter.reset(clearParameterSets: false)
                                }

                                do {
                                    if let sample = try converter.convert(au) {
                                        if Task.isCancelled { return }
                                        let accepted = sampleHandler?(sample) ?? true
                                        if Task.isCancelled { return }
                                        if accepted && !deliveredFirstFrame {
                                            deliveredFirstFrame = true
                                            await self?.handleFirstFrame(
                                                control: effectiveControl,
                                                width: sample.width,
                                                height: sample.height,
                                                generation: currentGen
                                            )
                                        }
                                    } else if !deliveredFirstFrame && !requestedKeyframe {
                                        requestedKeyframe = true
                                        continuation.yield(BrowserBoxH264Wire.encode(.keyframeRequest))
                                    }
                                } catch {
                                    if !deliveredFirstFrame {
                                        await self?.triggerFallback(
                                            generation: currentGen,
                                            reason: "Failed to initialize H.264 decoder."
                                        )
                                        return
                                    } else {
                                        converter.reset(clearParameterSets: false)
                                        continuation.yield(BrowserBoxH264Wire.encode(.keyframeRequest))
                                    }
                                }

                            case .clipboard(let text):
                                await self?.handleClipboard(text, generation: currentGen)

                            case .pong(let ts):
                                await self?.handlePong(ts, generation: currentGen)

                            case .unknown:
                                break
                            }
                        }
                    @unknown default:
                        break
                    }
                }
            } catch {
                if Task.isCancelled { return }
                await self?.handleSocketEnded(
                    generation: currentGen,
                    deliveredFirstFrame: deliveredFirstFrame,
                    errorDescription: error.localizedDescription
                )
            }
        }
    }

    func disconnect() {
        teardown(incrementGeneration: true)
    }

    /// Marks the decoder converter to wait for the next IDR keyframe and requests one from the server.
    func requestRecoveryKeyframe() {
        converterResetFlag?.withLock { $0 = true }
        sendKeyframeRequest()
    }

    func sendPause(_ paused: Bool) {
        let wasPaused = isPaused
        isPaused = paused
        enqueueOutbound(.pause(paused))
        if paused {
            firstFrameTimerTask?.cancel()
            firstFrameTimerTask = nil
        } else if wasPaused && !hasReceivedFirstFrame && socket != nil {
            armFirstFrameTimer(generation: generation)
        }
    }

    func sendKeyframeRequest() {
        enqueueOutbound(.keyframeRequest)
    }

    func sendPing(_ timestampMicros: UInt64 = UInt64(Date().timeIntervalSince1970 * 1_000_000)) {
        enqueueOutbound(.ping(timestampMicros))
    }

    func sendPointer(x: UInt16, y: UInt16, buttonMask: UInt8) {
        guard isControl else { return }
        enqueueOutbound(.pointer(x: x, y: y, buttonMask: buttonMask))
    }

    func sendKey(down: Bool, keysym: UInt32) {
        guard isControl else { return }
        enqueueOutbound(.key(down: down, keysym: keysym))
    }

    func sendClipboard(_ text: String) {
        guard isControl, !text.isEmpty else { return }
        enqueueOutbound(.clipboard(text))
    }

    private func enqueueOutbound(_ message: BrowserBoxH264Wire.ClientMessage) {
        guard let outboundContinuation else { return }
        outboundContinuation.yield(BrowserBoxH264Wire.encode(message))
    }

    private func handleMeta(_ meta: BrowserBoxH264Wire.StreamMeta, generation: UInt64) {
        guard self.generation == generation else { return }
        if meta.width > 0 { videoWidth = meta.width }
        if meta.height > 0 { videoHeight = meta.height }
        isControl = meta.control
        onMeta?(meta)
    }

    private func handleFirstFrame(control: Bool, width: Int, height: Int, generation: UInt64) {
        guard self.generation == generation else { return }
        firstFrameTimerTask?.cancel()
        firstFrameTimerTask = nil
        hasReceivedFirstFrame = true
        isConnected = true
        isControl = control
        if width > 0 { videoWidth = width }
        if height > 0 { videoHeight = height }
        startPingLoop(generation: generation)
        onFirstFrame?(control, videoWidth, videoHeight)
    }

    private func handleClipboard(_ text: String, generation: UInt64) {
        guard self.generation == generation else { return }
        onClipboard?(text)
    }

    private func handlePong(_ timestampMicros: UInt64, generation: UInt64) {
        guard self.generation == generation else { return }
        onPong?(timestampMicros)
    }

    private func armFirstFrameTimer(generation: UInt64) {
        firstFrameTimerTask?.cancel()
        firstFrameTimerTask = nil
        guard socket != nil, !hasReceivedFirstFrame, !isPaused, self.generation == generation else { return }
        let timeout = firstFrameTimeout
        firstFrameTimerTask = Task { [weak self] in
            try? await Task.sleep(for: timeout)
            guard !Task.isCancelled, let self, self.generation == generation, !self.hasReceivedFirstFrame, !self.isPaused else { return }
            self.triggerFallback(generation: generation, reason: "Timed out waiting for first H.264 keyframe.")
        }
    }

    private func handleSendFailed(generation: UInt64, errorDescription: String) {
        guard self.generation == generation else { return }
        handleSocketEnded(
            generation: generation,
            deliveredFirstFrame: hasReceivedFirstFrame,
            errorDescription: errorDescription
        )
    }

    private func handleSocketEnded(generation: UInt64, deliveredFirstFrame: Bool, errorDescription: String) {
        guard self.generation == generation else { return }
        if !deliveredFirstFrame && !hasReceivedFirstFrame {
            triggerFallback(generation: generation, reason: errorDescription)
        } else {
            teardown(incrementGeneration: true)
            onDisconnect?(nil)
        }
    }

    private func triggerFallback(generation: UInt64, reason: String) {
        guard self.generation == generation else { return }
        teardown(incrementGeneration: true)
        onFallbackRequired?(reason)
    }

    private func startPingLoop(generation: UInt64) {
        pingTask?.cancel()
        let interval = pingInterval
        pingTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: interval)
                guard !Task.isCancelled, let self, self.generation == generation, self.isConnected else { return }
                self.sendPing()
            }
        }
    }

    private func teardown(incrementGeneration: Bool) {
        if incrementGeneration { generation &+= 1 }
        firstFrameTimerTask?.cancel()
        firstFrameTimerTask = nil
        pingTask?.cancel()
        pingTask = nil
        receiveTask?.cancel()
        receiveTask = nil
        outboundContinuation?.finish()
        outboundContinuation = nil
        sendTask?.cancel()
        sendTask = nil
        converterResetFlag = nil
        socket?.cancel(with: .normalClosure, reason: nil)
        socket = nil
        isConnected = false
        isPaused = false
    }
}
