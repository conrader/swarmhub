@preconcurrency import AVFoundation
import CoreGraphics
import CoreMedia
import Foundation
import os

// MARK: - Binary Wire Protocol

/// Exact binary wire framing for Browser Box H.264 streaming over `/desktop/session/{ticket}`.
///
/// Frame envelope: `[u8 type][u32be payload_len][payload]`.
public enum BrowserBoxH264Wire {
    public static let headerLength = 5
    public static let videoAUHeaderLength = 13
    public static let maxPayloadLength = 16 * 1024 * 1024
    public static let maxClipboardBytes = 512 * 1024

    public enum FrameType: UInt8, Sendable {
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

    public enum PointerButton {
        public static let left: UInt8 = 1 << 0
        public static let middle: UInt8 = 1 << 1
        public static let right: UInt8 = 1 << 2
        public static let wheelUp: UInt8 = 1 << 3
        public static let wheelDown: UInt8 = 1 << 4
        public static let wheelLeft: UInt8 = 1 << 5
        public static let wheelRight: UInt8 = 1 << 6
    }

    public struct VideoAU: Equatable, Sendable {
        public let ptsMicros: UInt64
        public let flags: UInt8
        public let width: UInt16
        public let height: UInt16
        public let annexB: Data

        public init(ptsMicros: UInt64, flags: UInt8, width: UInt16, height: UInt16, annexB: Data) {
            self.ptsMicros = ptsMicros
            self.flags = flags
            self.width = width
            self.height = height
            self.annexB = annexB
        }

        public var isKeyframe: Bool { (flags & 0x01) != 0 }
    }

    public struct StreamMeta: Codable, Equatable, Sendable {
        public let width: Int
        public let height: Int
        public let fps: Int
        public let codec: String
        public let control: Bool

        private enum CodingKeys: String, CodingKey {
            case width, height, fps, codec, control
        }

        public init(width: Int, height: Int, fps: Int, codec: String, control: Bool) {
            self.width = width
            self.height = height
            self.fps = fps
            self.codec = codec
            self.control = control
        }

        public init(from decoder: Decoder) throws {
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

    public enum ServerMessage: Equatable, Sendable {
        case videoAU(VideoAU)
        case clipboard(String)
        case meta(StreamMeta)
        case pong(UInt64)
        case unknown(type: UInt8, payload: Data)
    }

    public enum ClientMessage: Equatable, Sendable {
        case pause(Bool)
        case keyframeRequest
        case ping(UInt64)
        case pointer(x: UInt16, y: UInt16, buttonMask: UInt8)
        case key(down: Bool, keysym: UInt32)
        case clipboard(String)
    }

    public enum WireError: Error, Equatable, Sendable {
        case payloadTooLarge(UInt32)
        case truncatedPayload(type: UInt8, expected: Int, actual: Int)
        case invalidPayloadLength(type: UInt8, expected: Int, actual: Int)
        case invalidUTF8(type: UInt8)
        case invalidJSON(String)
    }

    public struct RawFrame: Equatable, Sendable {
        public let type: UInt8
        public let payload: Data

        public init(type: UInt8, payload: Data) {
            self.type = type
            self.payload = payload
        }
    }

    /// Reassembles length-prefixed frames across arbitrary WebSocket message boundaries.
    public struct FrameDecoder: Sendable {
        public let maxPayloadLength: Int
        private var buffer = Data()

        public init(maxPayloadLength: Int = BrowserBoxH264Wire.maxPayloadLength) {
            self.maxPayloadLength = maxPayloadLength
        }

        public var bufferedByteCount: Int { buffer.count }

        public mutating func reset() {
            buffer.removeAll(keepingCapacity: false)
        }

        public mutating func append(_ chunk: Data) throws -> [RawFrame] {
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

        public mutating func decodeServerMessages(_ chunk: Data) throws -> [ServerMessage] {
            try append(chunk).map { try BrowserBoxH264Wire.decodeServer(type: $0.type, payload: $0.payload) }
        }
    }

    public static func encodeFrame(type: UInt8, payload: Data) -> Data {
        var out = Data(capacity: headerLength + payload.count)
        out.append(type)
        appendUInt32BE(UInt32(payload.count), to: &out)
        out.append(payload)
        return out
    }

    public static func encode(_ message: ClientMessage) -> Data {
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

    public static func encode(_ message: ServerMessage) -> Data {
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

    public static func decodeServer(type: UInt8, payload: Data) throws -> ServerMessage {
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

    public static func decodeClient(type: UInt8, payload: Data) throws -> ClientMessage {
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
    public static func capUTF8(_ text: String, maxBytes: Int = maxClipboardBytes) -> Data {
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

public enum H264ConversionError: Error, Equatable, Sendable {
    case emptyParameterSet
    case formatDescriptionFailed(OSStatus)
    case blockBufferFailed(OSStatus)
    case sampleBufferFailed(OSStatus)
}

/// Sendable wrapper for handing a freshly built `CMSampleBuffer` directly to `AVSampleBufferVideoRenderer`.
public final class BrowserBoxH264Sample: @unchecked Sendable {
    public let sampleBuffer: CMSampleBuffer
    public let isKeyframe: Bool
    public let width: Int
    public let height: Int
    public let ptsMicros: UInt64
    public let formatChanged: Bool

    public init(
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
public final class H264AnnexBConverter {
    public private(set) var formatDescription: CMVideoFormatDescription?
    public private(set) var lastSPS: Data?
    public private(set) var lastPPS: Data?
    public private(set) var hasDecodedKeyframe = false

    public init() {}

    public func reset(clearParameterSets: Bool = false) {
        hasDecodedKeyframe = false
        if clearParameterSets {
            formatDescription = nil
            lastSPS = nil
            lastPPS = nil
        }
    }

    /// Splits an Annex-B byte stream into raw NAL units (without start codes or preceding `trailing_zero_8bits`).
    public static func splitAnnexBNALUs(_ data: Data) -> [Data] {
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
    public static func avccData(fromSliceNALUs nalus: [Data]) -> Data {
        let total = nalus.reduce(0) { $0 + 4 + $1.count }
        var out = Data(capacity: total)
        for nalu in nalus {
            var lengthBE = UInt32(nalu.count).bigEndian
            withUnsafeBytes(of: &lengthBE) { out.append(contentsOf: $0) }
            out.append(nalu)
        }
        return out
    }

    public static func makeFormatDescription(sps: Data, pps: Data) throws -> CMVideoFormatDescription {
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

    public func convert(_ au: BrowserBoxH264Wire.VideoAU) throws -> BrowserBoxH264Sample? {
        try convert(
            annexB: au.annexB,
            ptsMicros: au.ptsMicros,
            isKeyframe: au.isKeyframe,
            width: Int(au.width),
            height: Int(au.height)
        )
    }

    public func convert(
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

// MARK: - X11 Keysym Constants & Scalar Mapping

/// Platform-agnostic X11 keysym constants and Unicode/character mappings.
public enum X11Keysym {
    // Modifier keysyms
    public static let shiftLeft: UInt32 = 0xFFE1
    public static let shiftRight: UInt32 = 0xFFE2
    public static let controlLeft: UInt32 = 0xFFE3
    public static let controlRight: UInt32 = 0xFFE4
    public static let capsLock: UInt32 = 0xFFE5
    public static let altLeft: UInt32 = 0xFFE9
    public static let altRight: UInt32 = 0xFFEA
    public static let superLeft: UInt32 = 0xFFEB
    public static let superRight: UInt32 = 0xFFEC

    // Common control / navigation keysyms
    public static let backSpace: UInt32 = 0xFF08
    public static let tab: UInt32 = 0xFF09
    public static let `return`: UInt32 = 0xFF0D
    public static let escape: UInt32 = 0xFF1B
    public static let home: UInt32 = 0xFF50
    public static let left: UInt32 = 0xFF51
    public static let up: UInt32 = 0xFF52
    public static let right: UInt32 = 0xFF53
    public static let down: UInt32 = 0xFF54
    public static let pageUp: UInt32 = 0xFF55
    public static let pageDown: UInt32 = 0xFF56
    public static let end: UInt32 = 0xFF57
    public static let insert: UInt32 = 0xFF63
    public static let kpEnter: UInt32 = 0xFF8D
    public static let delete: UInt32 = 0xFFFF

    public static func ctrlShortcutKeysym(forLetter letter: String) -> UInt32? {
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

    public static func keysym(forCharacters text: String) -> UInt32? {
        guard let scalar = text.unicodeScalars.first else { return nil }
        return keysym(forScalar: scalar)
    }

    public static func keysym(forScalar scalar: Unicode.Scalar) -> UInt32? {
        let value = scalar.value
        switch value {
        case 0x0008, 0x007F: return backSpace
        case 0x0009: return tab
        case 0x000A, 0x000D: return `return`
        case 0x001B: return escape
        case 0x0020...0x007E: return value
        case 0x00A0...0x00FF: return value
        // Apple PUA function key mappings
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
        case 0xF700...0xF8FF: return nil
        case 0x0100...0x10FFFF: return 0x0100_0000 | value
        default: return nil
        }
    }
}

// MARK: - Coordinate Mapping & Video Renderer Bridge

/// Pure, unit-testable coordinate mapper from view points to remote desktop pixels
/// inside an aspect-fit (`AVLayerVideoGravity.resizeAspect`) video rect.
public enum VideoCoordinateMapper {
    /// Computes the aspect-fit rectangle of `videoSize` centered inside `viewSize`.
    public static func aspectFitRect(viewSize: CGSize, videoSize: CGSize) -> CGRect {
        guard viewSize.width > 0, viewSize.height > 0,
              videoSize.width > 0, videoSize.height > 0 else {
            return .zero
        }
        let scale = min(viewSize.width / videoSize.width, viewSize.height / videoSize.height)
        let width = videoSize.width * scale
        let height = videoSize.height * scale
        let x = (viewSize.width - width) * 0.5
        let y = (viewSize.height - height) * 0.5
        return CGRect(x: x, y: y, width: width, height: height)
    }

    /// Maps a point in view coordinates (points, independent of Retina backing scale)
    /// into clamped top-left remote pixel coordinates `(0..<videoWidth, 0..<videoHeight)`.
    ///
    /// - Parameters:
    ///   - point: Point in the view's logical coordinate space (`bounds`).
    ///   - viewSize: View bounds size in points.
    ///   - videoSize: Remote video dimensions in pixels (e.g. `1280×800`).
    ///   - isFlipped: `false` for standard AppKit bottom-left origin; `true` for UIKit top-left origin.
    public static func mapPoint(
        _ point: CGPoint,
        viewSize: CGSize,
        videoSize: CGSize,
        isFlipped: Bool = false
    ) -> (x: UInt16, y: UInt16)? {
        let fit = aspectFitRect(viewSize: viewSize, videoSize: videoSize)
        guard fit.width > 0, fit.height > 0 else { return nil }

        let nx = min(1.0, max(0.0, (point.x - fit.minX) / fit.width))
        let rawNY = isFlipped
            ? (point.y - fit.minY) / fit.height
            : (fit.maxY - point.y) / fit.height
        let ny = min(1.0, max(0.0, rawNY))

        let maxX = max(0, Int(videoSize.width) - 1)
        let maxY = max(0, Int(videoSize.height) - 1)
        let px = min(maxX, max(0, Int((nx * Double(videoSize.width)).rounded(.down))))
        let py = min(maxY, max(0, Int((ny * Double(videoSize.height)).rounded(.down))))

        return (UInt16(clamping: px), UInt16(clamping: py))
    }
}

/// Minimal abstraction over `AVSampleBufferVideoRenderer` for deterministic testing.
public protocol BrowserBoxVideoRenderer: AnyObject {
    var status: AVQueuedSampleBufferRenderingStatus { get }
    var requiresFlushToResumeDecoding: Bool { get }
    var isReadyForMoreMediaData: Bool { get }
    func enqueue(_ sampleBuffer: CMSampleBuffer)
    func flush()
    func flushRemovingDisplayedImage()
}

extension AVSampleBufferVideoRenderer: BrowserBoxVideoRenderer {
    public func flushRemovingDisplayedImage() {
        flush(removingDisplayedImage: true, completionHandler: nil)
    }
}

public enum BrowserBoxEnqueueResult: Equatable, Sendable {
    case enqueued(recovered: Bool)
    case needsKeyframe
    case droppedAwaitingKeyframe
    case decodeFailed
}

/// Thread-safe bridge allowing the H.264 receive loop to enqueue `CMSampleBuffer`s straight
/// into `AVSampleBufferVideoRenderer` without hopping to the main thread per frame.
public final class BrowserBoxRendererBridge: @unchecked Sendable {
    private struct State {
        var awaitingKeyframe = false
        var enqueuedCount: UInt64 = 0
        var lastReportedFailureEnqueuedCount: UInt64?
    }

    private let renderer: any BrowserBoxVideoRenderer
    private let stateLock = OSAllocatedUnfairLock(initialState: State())

    public init(renderer: any BrowserBoxVideoRenderer) {
        self.renderer = renderer
    }

    public var isAwaitingKeyframe: Bool {
        stateLock.withLock { $0.awaitingKeyframe }
    }

    public func enqueue(_ sample: BrowserBoxH264Sample) -> BrowserBoxEnqueueResult {
        stateLock.withLock { state in
            if renderer.status == .failed {
                renderer.flush()
                state.awaitingKeyframe = true
                let isNewFailure = state.lastReportedFailureEnqueuedCount != state.enqueuedCount
                state.lastReportedFailureEnqueuedCount = state.enqueuedCount
                if isNewFailure {
                    return .decodeFailed
                }
                if !sample.isKeyframe {
                    return .droppedAwaitingKeyframe
                }
            } else if renderer.requiresFlushToResumeDecoding {
                renderer.flush()
                state.awaitingKeyframe = true
                if !sample.isKeyframe {
                    return .needsKeyframe
                }
            }

            let wasAwaitingKeyframe = state.awaitingKeyframe
            if state.awaitingKeyframe {
                if !sample.isKeyframe {
                    return .droppedAwaitingKeyframe
                }
                state.awaitingKeyframe = false
            }

            guard renderer.isReadyForMoreMediaData else {
                state.awaitingKeyframe = true
                return .needsKeyframe
            }

            state.enqueuedCount &+= 1
            renderer.enqueue(sample.sampleBuffer)
            if renderer.status == .failed {
                renderer.flush()
                state.awaitingKeyframe = true
                state.lastReportedFailureEnqueuedCount = state.enqueuedCount
                return .decodeFailed
            }
            return .enqueued(recovered: wasAwaitingKeyframe)
        }
    }

    /// Flushes the renderer after `didFailToDecodeNotification` and returns `true` only if a failure
    /// has not already been reported for the most recently enqueued frame.
    public func recordFailureNotification() -> Bool {
        stateLock.withLock { state in
            renderer.flush()
            state.awaitingKeyframe = true
            guard state.lastReportedFailureEnqueuedCount != state.enqueuedCount else {
                return false
            }
            state.lastReportedFailureEnqueuedCount = state.enqueuedCount
            return true
        }
    }

    public func flush(removeImage: Bool, resetFailureTracking: Bool = false) {
        stateLock.withLock { state in
            if removeImage {
                renderer.flushRemovingDisplayedImage()
            } else {
                renderer.flush()
            }
            state.awaitingKeyframe = true
            if resetFailureTracking {
                state.lastReportedFailureEnqueuedCount = nil
            }
        }
    }
}

// MARK: - WebSocket Client

public enum BrowserBoxH264SocketError: Error, LocalizedError, Equatable, Sendable {
    case httpStatus(Int, String? = nil)

    public var errorDescription: String? {
        switch self {
        case .httpStatus(409, let detail):
            return detail ?? "Another device currently has control."
        case .httpStatus(let code, let detail):
            return detail ?? "WebSocket handshake failed with HTTP \(code)."
        }
    }
}

/// Abstraction over `URLSessionWebSocketTask` so the H.264 stream client is unit-testable without real sockets.
public protocol BrowserBoxH264Socket: AnyObject, Sendable {
    var httpStatusCode: Int? { get }
    func resume()
    func receive() async throws -> URLSessionWebSocketTask.Message
    func send(_ data: Data) async throws
    func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?)
}

public extension BrowserBoxH264Socket {
    var httpStatusCode: Int? { nil }
}

public final class URLSessionBrowserBoxH264Socket: BrowserBoxH264Socket, @unchecked Sendable {
    private let task: URLSessionWebSocketTask

    public init(task: URLSessionWebSocketTask) {
        self.task = task
        self.task.maximumMessageSize = BrowserBoxH264Wire.maxPayloadLength + BrowserBoxH264Wire.headerLength
    }

    public var httpStatusCode: Int? {
        (task.response as? HTTPURLResponse)?.statusCode
    }

    public func resume() { task.resume() }
    public func receive() async throws -> URLSessionWebSocketTask.Message { try await task.receive() }
    public func send(_ data: Data) async throws { try await task.send(.data(data)) }
    public func cancel(with closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        task.cancel(with: closeCode, reason: reason)
    }
}

/// How long a screen stays on VNC after H.264 gave up. One slow start must not cost every later open the faster stream:
/// VNC needs several round trips more to its first picture.
public struct BrowserBoxH264Fallback: Equatable, Sendable {
    /// The first pause; each further failure in a row doubles it, up to `longestPause`.
    public static let firstPause: TimeInterval = 2 * 60
    public static let longestPause: TimeInterval = 30 * 60

    private var failures = 0
    private var pausedUntil: Date?
    private var off = false

    public init() {}

    /// Whether the next open uses VNC.
    public func isActive(at now: Date = .now) -> Bool {
        if off { return true }
        guard let pausedUntil else { return false }
        return now < pausedUntil
    }

    /// The stream was too slow or broke off before its first picture: worth another try later.
    public mutating func gaveUp(at now: Date = .now) {
        failures += 1
        let pause = Self.firstPause * pow(2, Double(min(failures, 10) - 1))
        pausedUntil = now.addingTimeInterval(min(pause, Self.longestPause))
    }

    /// This device cannot play the stream, or the server refuses it: no other try.
    public mutating func turnOff() { off = true }

    public mutating func pictureArrived() { self = BrowserBoxH264Fallback() }
}

/// Manages the native H.264 binary WebSocket connection to `/desktop/session/<ticket>`,
/// 409 Conflict detection, first-keyframe timeout + automatic VNC fallback signaling, and FIFO-ordered outbound frames.
@MainActor public final class BrowserBoxH264Client {
    /// How long the server may stay silent before the first picture. The SSH channel, the WebSocket upgrade and the box's
    /// door each cost a round trip, and a slow link takes most of a second for one. Falling back costs more than waiting:
    /// a new ticket, a page and the whole RFB handshake.
    public static let defaultFirstFrameTimeout: Duration = .seconds(8)
    /// The same once the stream itself answered: only the encoder's start and one keyframe are left.
    public static let defaultEncoderStartTimeout: Duration = .seconds(5)
    /// The longest wait for the first picture, whatever keeps arriving.
    public static let defaultFirstFrameLimit: Duration = .seconds(20)
    public static let defaultPingInterval: Duration = .seconds(20)
    nonisolated static let firstFrameTimeoutReason = "Timed out waiting for first H.264 keyframe."
    public nonisolated static let conflictMessage = "Another device currently has control."

    private nonisolated static let sharedSession: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.waitsForConnectivity = false
        config.timeoutIntervalForRequest = 30
        return URLSession(configuration: config)
    }()

    public var firstFrameTimeout: Duration = BrowserBoxH264Client.defaultFirstFrameTimeout
    public var encoderStartTimeout: Duration = BrowserBoxH264Client.defaultEncoderStartTimeout
    public var firstFrameLimit: Duration = BrowserBoxH264Client.defaultFirstFrameLimit
    public var pingInterval: Duration = BrowserBoxH264Client.defaultPingInterval

    public var makeSocket: @Sendable (URLRequest) -> any BrowserBoxH264Socket = { request in
        URLSessionBrowserBoxH264Socket(task: BrowserBoxH264Client.sharedSession.webSocketTask(with: request))
    }

    /// Invoked off the main actor as soon as each `CMSampleBuffer` is constructed, enabling zero-hop VideoToolbox enqueue.
    /// Returns `true` if the sample was accepted for rendering (counts as a delivered frame), or `false` if dropped/failed.
    public var onSampleBuffer: (@Sendable (BrowserBoxH264Sample) -> Bool)?
    public var onMeta: ((BrowserBoxH264Wire.StreamMeta) -> Void)?
    public var onFirstFrame: ((_ control: Bool, _ width: Int, _ height: Int) -> Void)?
    public var onClipboard: ((String) -> Void)?
    public var onPong: ((UInt64) -> Void)?
    /// Invoked when the server rejects the WebSocket upgrade with HTTP 409 Conflict (e.g. another device holds control).
    public var onConflict: ((String) -> Void)?
    public var onFallbackRequired: ((String) -> Void)?
    public var onDisconnect: ((String?) -> Void)?

    public private(set) var isConnected = false
    public private(set) var isControl = false
    public private(set) var isPaused = false
    public private(set) var hasReceivedFirstFrame = false
    public private(set) var videoWidth = 1280
    public private(set) var videoHeight = 800

    private var generation: UInt64 = 0
    private var socket: (any BrowserBoxH264Socket)?
    private var receiveTask: Task<Void, Never>?
    private var sendTask: Task<Void, Never>?
    private var firstFrameTimerTask: Task<Void, Never>?
    /// When `firstFrameTimerTask` fires.
    private var firstFrameTimerEnd: ContinuousClock.Instant?
    /// When the wait for the first picture ends for good; set when it begins, cleared while paused.
    private var firstFrameDeadline: ContinuousClock.Instant?
    /// The server sent something on this connection.
    private var streamAnswered = false
    private var pingTask: Task<Void, Never>?
    private var outboundContinuation: AsyncStream<Data>.Continuation?
    private var converterResetFlag: OSAllocatedUnfairLock<Bool>?

    public init() {}

    deinit {
        receiveTask?.cancel()
        sendTask?.cancel()
        firstFrameTimerTask?.cancel()
        pingTask?.cancel()
        outboundContinuation?.finish()
        socket?.cancel(with: .goingAway, reason: nil)
    }

    public func connect(path: String, control: Bool, connection: URL, paused: Bool = false) {
        teardown(incrementGeneration: true)
        let currentGen = generation
        isControl = control
        isPaused = paused
        hasReceivedFirstFrame = false
        isConnected = false

        guard let request = BrowserBoxURL.socketRequest(path: path, base: connection) else {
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
                    let conflict = Self.conflictDetail(control: control, socketStatus: ws.httpStatusCode, error: error)
                    continuation.finish()
                    ws.cancel(with: .abnormalClosure, reason: nil)
                    await self?.handleSendFailed(
                        generation: currentGen,
                        errorDescription: error.localizedDescription,
                        conflictDetail: conflict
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
                        if !deliveredFirstFrame {
                            await self?.handleStreamProgress(generation: currentGen)
                        }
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
                let conflict = Self.conflictDetail(control: expectedControl, socketStatus: ws.httpStatusCode, error: error)
                await self?.handleSocketEnded(
                    generation: currentGen,
                    deliveredFirstFrame: deliveredFirstFrame,
                    errorDescription: error.localizedDescription,
                    conflictDetail: conflict
                )
            }
        }
    }

    public func disconnect() {
        teardown(incrementGeneration: true)
    }

    /// Marks the decoder converter to wait for the next IDR keyframe and requests one from the server.
    public func requestRecoveryKeyframe() {
        converterResetFlag?.withLock { $0 = true }
        sendKeyframeRequest()
    }

    public func sendPause(_ paused: Bool) {
        let wasPaused = isPaused
        isPaused = paused
        enqueueOutbound(.pause(paused))
        if paused {
            firstFrameTimerTask?.cancel()
            firstFrameTimerTask = nil
            firstFrameDeadline = nil
        } else if wasPaused && !hasReceivedFirstFrame && socket != nil {
            armFirstFrameTimer(generation: generation)
        }
    }

    public func sendKeyframeRequest() {
        enqueueOutbound(.keyframeRequest)
    }

    public func sendPing(_ timestampMicros: UInt64 = UInt64(Date().timeIntervalSince1970 * 1_000_000)) {
        enqueueOutbound(.ping(timestampMicros))
    }

    public func sendPointer(x: UInt16, y: UInt16, buttonMask: UInt8) {
        guard isControl else { return }
        enqueueOutbound(.pointer(x: x, y: y, buttonMask: buttonMask))
    }

    public func sendKey(down: Bool, keysym: UInt32) {
        guard isControl else { return }
        enqueueOutbound(.key(down: down, keysym: keysym))
    }

    public func sendClipboard(_ text: String) {
        guard isControl, !text.isEmpty else { return }
        enqueueOutbound(.clipboard(text))
    }

    /// Any number of people may watch, so only a controller can meet another one. Older servers answer 409 for every
    /// screen they could not reach; a watcher then falls back like after any other failure.
    private nonisolated static func conflictDetail(control: Bool, socketStatus: Int?, error: Error) -> String? {
        guard control else { return nil }
        if case BrowserBoxH264SocketError.httpStatus(409, let detail) = error {
            return detail ?? conflictMessage
        }
        if socketStatus == 409 {
            return conflictMessage
        }
        return nil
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
        guard socket != nil, !hasReceivedFirstFrame, !isPaused, self.generation == generation else { return }
        let now = ContinuousClock.now
        let deadline = firstFrameDeadline ?? now.advanced(by: firstFrameLimit)
        firstFrameDeadline = deadline
        // Each message arms the timer again: a new task at every one might never get to run.
        if now >= deadline {
            triggerFallback(generation: generation, reason: Self.firstFrameTimeoutReason)
            return
        }
        let silence = streamAnswered ? min(firstFrameTimeout, encoderStartTimeout) : firstFrameTimeout
        let end = min(now.advanced(by: silence), deadline)
        // Already waiting for the limit, which does not move.
        if firstFrameTimerTask != nil, end == deadline, firstFrameTimerEnd == deadline { return }
        firstFrameTimerTask?.cancel()
        firstFrameTimerEnd = end
        firstFrameTimerTask = Task { [weak self] in
            try? await Task.sleep(until: end, clock: .continuous)
            guard !Task.isCancelled, let self, self.generation == generation, !self.hasReceivedFirstFrame, !self.isPaused else { return }
            self.triggerFallback(generation: generation, reason: Self.firstFrameTimeoutReason)
        }
    }

    /// Something arrived before the first picture: the connection works, so the silence is counted from here.
    private func handleStreamProgress(generation: UInt64) {
        guard self.generation == generation, !hasReceivedFirstFrame else { return }
        streamAnswered = true
        armFirstFrameTimer(generation: generation)
    }

    private func handleSendFailed(generation: UInt64, errorDescription: String, conflictDetail: String?) {
        guard self.generation == generation else { return }
        handleSocketEnded(
            generation: generation,
            deliveredFirstFrame: hasReceivedFirstFrame,
            errorDescription: errorDescription,
            conflictDetail: conflictDetail
        )
    }

    private func handleSocketEnded(
        generation: UInt64,
        deliveredFirstFrame: Bool,
        errorDescription: String,
        conflictDetail: String?
    ) {
        guard self.generation == generation else { return }
        if let conflictDetail {
            teardown(incrementGeneration: true)
            if let onConflict {
                onConflict(conflictDetail)
            } else {
                onDisconnect?(conflictDetail)
            }
            return
        }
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
        firstFrameDeadline = nil
        streamAnswered = false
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
