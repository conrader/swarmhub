import Foundation

enum MeetingCaptureMode: String, CaseIterable, Identifiable, Codable, Sendable {
    case call
    case offline

    var id: String { rawValue }

    var label: String {
        switch self {
        case .call: "Call (Mic+System)"
        case .offline: "Offline Mic"
        }
    }

    var shortLabel: String {
        switch self {
        case .call: "Call"
        case .offline: "Offline"
        }
    }
}

enum MeetingVisibility: String, CaseIterable, Identifiable, Codable, Sendable {
    case work
    case personal

    var id: String { rawValue }

    var label: String {
        switch self {
        case .work: "Work"
        case .personal: "Personal"
        }
    }

    var targetProject: String {
        switch self {
        case .work: "second-brain"
        case .personal: "second-brain-personal"
        }
    }

    var detailLabel: String {
        "\(label) (\(targetProject))"
    }
}

enum MeetingTranscriptionEngine: String, CaseIterable, Identifiable, Codable, Sendable {
    case local
    case deAPI = "deapi"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .local: "Local ($0)"
        case .deAPI: "deAPI WhisperLargeV3Ct2"
        }
    }

    var shortLabel: String {
        switch self {
        case .local: "Local ($0)"
        case .deAPI: "deAPI"
        }
    }
}

/// Pure pricing calculator matching the approved spec and deAPI WhisperLargeV3Ct2 rates.
enum MeetingPriceEstimate {
    static let hourlyDiarizedUSD: Double = 0.078
    static let hourlyPlainUSD: Double = 0.052
    static let jobOverheadUSD: Double = 0.005

    static func estimatedUSD(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) -> Double {
        guard engine == .deAPI else { return 0.0 }
        let clamped = durationSeconds.isFinite && durationSeconds > 0 ? durationSeconds : 0
        guard clamped > 0 else { return 0.0 }
        let rate = diarize ? hourlyDiarizedUSD : hourlyPlainUSD
        let raw = (clamped / 3600.0) * rate + jobOverheadUSD
        return (raw * 10_000.0).rounded() / 10_000.0
    }

    static func formattedPrice(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) -> String {
        let amount = estimatedUSD(durationSeconds: durationSeconds, engine: engine, diarize: diarize)
        if engine == .local || amount <= 0 {
            return "$0.00"
        }
        return String(format: "~$%.3f USD", amount)
    }
}

enum MeetingTimeFormatter {
    static func format(_ seconds: TimeInterval) -> String {
        let clamped = seconds.isFinite && seconds > 0 ? Int(seconds.rounded(.down)) : 0
        let hours = clamped / 3600
        let minutes = (clamped % 3600) / 60
        let secs = clamped % 60
        if hours > 0 {
            return String(format: "%02d:%02d:%02d", hours, minutes, secs)
        }
        return String(format: "%02d:%02d", minutes, secs)
    }
}

struct MeetingTranscriptSegment: Codable, Equatable, Sendable {
    let start: Double
    let end: Double
    let speaker: String?
    let channel: String?
    let text: String
    let engine: String?
    let costUsd: Double?
    let markers: [String]

    enum CodingKeys: String, CodingKey {
        case start, end, speaker, channel, text, engine, markers
        case costUsd = "cost_usd"
    }

    init(
        start: Double,
        end: Double,
        speaker: String?,
        channel: String?,
        text: String,
        engine: String? = nil,
        costUsd: Double? = nil,
        markers: [String] = []
    ) {
        self.start = start
        self.end = end
        self.speaker = speaker
        self.channel = channel
        self.text = text
        self.engine = engine
        self.costUsd = costUsd
        self.markers = markers
    }
}

struct MeetingClientTranscript: Codable, Equatable, Sendable {
    let engine: String
    let segments: [MeetingTranscriptSegment]
}

struct MeetingUploadMetadata: Codable, Equatable, Sendable {
    let title: String
    let mode: MeetingCaptureMode
    let visibility: MeetingVisibility
    let engine: MeetingTranscriptionEngine
    let sourceApp: String?
    let durationSeconds: Double
    let startedAt: String
    let language: String?
    let diarize: Bool
    let participants: [String]
    let micOnlyFallback: Bool
    let clientTranscript: MeetingClientTranscript?

    enum CodingKeys: String, CodingKey {
        case title, mode, visibility, engine, language, diarize, participants
        case sourceApp = "source_app"
        case durationSeconds = "duration_seconds"
        case startedAt = "started_at"
        case micOnlyFallback = "mic_only_fallback"
        case clientTranscript = "client_transcript"
    }
}

struct MeetingUploadReceipt: Codable, Equatable, Sendable {
    let meetingId: String
    let title: String
    let mode: MeetingCaptureMode
    let visibility: MeetingVisibility
    let rawDir: String
    let wikiPath: String
    let project: String
    let projectNoteId: Int64?
    let engine: String
    let costUsd: Double
    let durationMin: UInt64
    let audioSha256: String
    let corpusIndexed: Bool
    let jarvisNotified: Bool
    let summary: String
    let actionItems: [String]
    let warnings: [String]
}

struct MeetingPendingUpload: Codable, Equatable, Identifiable, Sendable {
    let id: UUID
    let createdAt: Date
    let metadata: MeetingUploadMetadata
    let chunkPaths: [String]
    var sessionDirectoryPath: String? = nil
    var leftChannelPath: String? = nil
    var rightChannelPath: String? = nil
    var lastError: String?
}

enum MeetingProcessingStage: Equatable, Sendable {
    case compressing
    case transcribingLocal
    case awaitingUploadConfirmation(estimatedUSD: Double)
    case uploading

    var label: String {
        switch self {
        case .compressing: "Compressing M4A…"
        case .transcribingLocal: "Transcribing locally ($0)…"
        case .awaitingUploadConfirmation(let usd):
            String(format: "Ready to upload (est. ~$%.3f USD)", usd)
        case .uploading: "Uploading to workspace…"
        }
    }
}

enum MeetingRecorderState: Equatable, Sendable {
    case idle
    case recording(startedAt: Date, micOnlyFallback: Bool)
    case processing(MeetingProcessingStage)
    case completed(MeetingUploadReceipt)
    case failed(String)

    var isRecording: Bool {
        if case .recording = self { return true }
        return false
    }

    var isBusy: Bool {
        switch self {
        case .recording, .processing: true
        case .idle, .completed, .failed: false
        }
    }
}
