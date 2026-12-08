import AudioToolbox
import CoreAudio
import Foundation

enum ProcessTapError: LocalizedError, Equatable, Sendable {
    case unsupportedOS
    case permissionDenied
    case creationFailed(OSStatus)
    case aggregateDeviceFailed(OSStatus)
    case ioProcFailed(OSStatus)

    var errorDescription: String? {
        switch self {
        case .unsupportedOS:
            "System audio capture requires macOS 14.2 or later."
        case .permissionDenied:
            "System audio capture permission was denied."
        case .creationFailed(let status):
            "Could not create CoreAudio process tap (OSStatus \(status))."
        case .aggregateDeviceFailed(let status):
            "Could not create CoreAudio aggregate tap device (OSStatus \(status))."
        case .ioProcFailed(let status):
            "Could not start CoreAudio tap I/O stream (OSStatus \(status))."
        }
    }

    /// Maps CoreAudio errors that signify missing System Audio Recording Only TCC permission.
    static func classifyTapStatus(_ status: OSStatus) -> ProcessTapError {
        // CoreAudio returns kAudioHardwareIllegalOperationError ('nope' / 1852797029) or
        // kAudioHardwareNotRunningError / permission denial when NSAudioCaptureUsageDescription TCC is denied.
        if status == OSStatus(kAudioHardwareIllegalOperationError)
            || status == OSStatus(kAudioHardwareUnsupportedOperationError)
            || status == -54 // permErr
        {
            return .permissionDenied
        }
        return .creationFailed(status)
    }
}

/// Captures system audio using CoreAudio Process Tap (`AudioHardwareCreateProcessTap`, macOS 14.2+).
/// Audio-only: uses `NSAudioCaptureUsageDescription` with zero ScreenCaptureKit or Screen Recording prompts.
final class CoreAudioProcessTap: @unchecked Sendable {
    private let ringBuffer: AudioFloatRingBuffer
    private let lock = NSLock()
    private var tapID: AudioObjectID = kAudioObjectUnknown
    private var aggregateDeviceID: AudioObjectID = kAudioObjectUnknown
    private var ioProcID: AudioDeviceIOProcID?
    private var isRunning = false
    private(set) var sampleRate: Double = MeetingAudioMixer.sampleRate

    init(ringBuffer: AudioFloatRingBuffer) {
        self.ringBuffer = ringBuffer
    }

    deinit {
        stop()
    }

    func start() throws {
        guard #available(macOS 14.2, *) else {
            throw ProcessTapError.unsupportedOS
        }
        lock.lock()
        defer { lock.unlock() }
        guard !isRunning else { return }

        // Exclude our own PID so SwarmHub audio never feeds back into the tap.
        let excludedProcesses = Self.currentProcessAudioObjectID().map { [$0] } ?? []
        let description = CATapDescription(monoGlobalTapButExcludeProcesses: excludedProcesses)
        description.name = "SwarmHub Meeting System Audio Tap"
        description.uuid = UUID()
        description.isPrivate = true
        description.muteBehavior = .unmuted

        var createdTapID: AudioObjectID = kAudioObjectUnknown
        let tapStatus = AudioHardwareCreateProcessTap(description, &createdTapID)
        guard tapStatus == noErr, createdTapID != kAudioObjectUnknown else {
            throw ProcessTapError.classifyTapStatus(tapStatus)
        }
        self.tapID = createdTapID

        // Query tap's stream format to discover sample rate (fall back to 48 kHz if unavailable).
        if let asbd = Self.readTapFormat(tapID: createdTapID), asbd.mSampleRate > 0 {
            self.sampleRate = asbd.mSampleRate
        }

        let tapUID = Self.readTapUID(tapID: createdTapID) ?? description.uuid.uuidString
        let aggregateUID = "com.konrad.swarmhub.meeting-tap.\(UUID().uuidString)"
        let aggregateDescription: [String: Any] = [
            kAudioAggregateDeviceNameKey: "SwarmHub Meeting Tap Aggregate",
            kAudioAggregateDeviceUIDKey: aggregateUID,
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceIsStackedKey: false,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceTapListKey: [
                [
                    kAudioSubTapUIDKey: tapUID,
                    kAudioSubTapDriftCompensationKey: true,
                ]
            ],
        ]

        var createdAggregateID: AudioObjectID = kAudioObjectUnknown
        let aggStatus = AudioHardwareCreateAggregateDevice(aggregateDescription as CFDictionary, &createdAggregateID)
        guard aggStatus == noErr, createdAggregateID != kAudioObjectUnknown else {
            cleanupLocked()
            throw ProcessTapError.aggregateDeviceFailed(aggStatus)
        }
        self.aggregateDeviceID = createdAggregateID

        let buffer = self.ringBuffer
        var createdIOProcID: AudioDeviceIOProcID?
        let ioStatus = AudioDeviceCreateIOProcIDWithBlock(
            &createdIOProcID,
            createdAggregateID,
            nil
        ) { _, inInputData, _, _, _ in
            let list = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: inInputData))
            for audioBuf in list {
                guard let mData = audioBuf.mData, audioBuf.mDataByteSize > 0 else { continue }
                let channels = max(1, Int(audioBuf.mNumberChannels))
                let floatCount = Int(audioBuf.mDataByteSize) / MemoryLayout<Float>.size
                guard floatCount > 0 else { continue }
                let floats = mData.assumingMemoryBound(to: Float.self)
                if channels == 1 {
                    buffer.write(UnsafeBufferPointer(start: floats, count: floatCount))
                } else {
                    let frames = floatCount / channels
                    guard frames > 0 else { continue }
                    var mono = Array(repeating: Float(0), count: frames)
                    let scale = 1.0 / Float(channels)
                    for f in 0..<frames {
                        var sum: Float = 0
                        for c in 0..<channels {
                            sum += floats[f * channels + c]
                        }
                        mono[f] = sum * scale
                    }
                    buffer.write(mono)
                }
            }
        }
        guard ioStatus == noErr, let createdIOProcID else {
            cleanupLocked()
            throw ProcessTapError.ioProcFailed(ioStatus)
        }
        self.ioProcID = createdIOProcID

        let startStatus = AudioDeviceStart(createdAggregateID, createdIOProcID)
        guard startStatus == noErr else {
            cleanupLocked()
            throw ProcessTapError.ioProcFailed(startStatus)
        }
        self.isRunning = true
    }

    func stop() {
        lock.lock()
        defer { lock.unlock() }
        cleanupLocked()
    }

    private func cleanupLocked() {
        isRunning = false
        if aggregateDeviceID != kAudioObjectUnknown, let proc = ioProcID {
            _ = AudioDeviceStop(aggregateDeviceID, proc)
            _ = AudioDeviceDestroyIOProcID(aggregateDeviceID, proc)
        }
        ioProcID = nil
        if aggregateDeviceID != kAudioObjectUnknown {
            _ = AudioHardwareDestroyAggregateDevice(aggregateDeviceID)
            aggregateDeviceID = kAudioObjectUnknown
        }
        if #available(macOS 14.2, *), tapID != kAudioObjectUnknown {
            _ = AudioHardwareDestroyProcessTap(tapID)
            tapID = kAudioObjectUnknown
        }
    }

    private static func currentProcessAudioObjectID() -> AudioObjectID? {
        var pid = ProcessInfo.processInfo.processIdentifier
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyTranslatePIDToProcessObject,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var processObject: AudioObjectID = kAudioObjectUnknown
        var outSize = UInt32(MemoryLayout<AudioObjectID>.size)
        let status = AudioObjectGetPropertyData(
            AudioObjectID(kAudioObjectSystemObject),
            &address,
            UInt32(MemoryLayout<pid_t>.size),
            &pid,
            &outSize,
            &processObject
        )
        guard status == noErr, processObject != kAudioObjectUnknown else { return nil }
        return processObject
    }

    private static func readTapUID(tapID: AudioObjectID) -> String? {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioTapPropertyUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var uid: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        let status = AudioObjectGetPropertyData(tapID, &address, 0, nil, &size, &uid)
        guard status == noErr, let cfStr = uid?.takeRetainedValue() else { return nil }
        return cfStr as String
    }

    private static func readTapFormat(tapID: AudioObjectID) -> AudioStreamBasicDescription? {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioTapPropertyFormat,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var asbd = AudioStreamBasicDescription()
        var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        let status = AudioObjectGetPropertyData(tapID, &address, 0, nil, &size, &asbd)
        guard status == noErr else { return nil }
        return asbd
    }
}
