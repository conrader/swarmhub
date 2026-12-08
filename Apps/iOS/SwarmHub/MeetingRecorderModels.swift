import Foundation

enum MeetingCaptureMode: String, CaseIterable, Identifiable, Codable, Sendable {
    case call
    case offline

    var id: String { rawValue }

    var label: String {
        switch self {
        case .call: "Call"
        case .offline: "Voice / Offline"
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
        case .local: "Local / Server ($0)"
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

/// Pure pricing calculator matching `HerdrWorkspace/src/meetings/deapi.rs` and macOS `MeetingPriceEstimate`.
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

    static func compactDuration(_ seconds: TimeInterval) -> String {
        let clamped = seconds.isFinite && seconds > 0 ? Int(seconds.rounded()) : 0
        if clamped < 60 {
            return "\(max(1, clamped))s"
        }
        let mins = clamped / 60
        if mins < 60 {
            return "\(mins)m"
        }
        let hours = mins / 60
        let remMins = mins % 60
        return remMins == 0 ? "\(hours)h" : "\(hours)h \(remMins)m"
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
    let engine: String?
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

    static let maxTitleUnicodeScalars = 160

    static func clampTitle(_ raw: String, maxScalars: Int = maxTitleUnicodeScalars) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, maxScalars > 0 else { return "" }
        if trimmed.unicodeScalars.count <= maxScalars {
            return trimmed
        }
        return String(trimmed.unicodeScalars.prefix(maxScalars))
    }
}

enum MeetingWorkspaceIdentity {
    static func key(for baseURL: URL) -> String {
        guard var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false) else {
            return baseURL.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/")).lowercased()
        }
        components.scheme = components.scheme?.lowercased()
        components.host = components.host?.lowercased()
        if components.path == "/" { components.path = "" }
        while components.path.hasSuffix("/") { components.path.removeLast() }
        return components.string ?? baseURL.absoluteString.lowercased()
    }

    static func displayName(for workspaceKey: String) -> String {
        if let url = URL(string: workspaceKey), let host = url.host {
            if let port = url.port {
                return "\(host):\(port)"
            }
            return host
        }
        return workspaceKey
    }
}

struct MeetingQuoteResponse: Decodable, Equatable, Sendable {
    let engine: String
    let estimatedUsd: Double
    let source: String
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

struct RecentMeetingsResponse: Decodable, Equatable, Sendable {
    let meetings: [RecentMeetingItem]
}

/// Decodes `GET /api/meetings` entries matching `RawMetaFile` in `HerdrWorkspace/src/meetings.rs`.
struct RecentMeetingItem: Decodable, Equatable, Identifiable, Sendable {
    let meetingId: String
    let title: String
    let mode: MeetingCaptureMode
    let visibility: MeetingVisibility
    let sourceApp: String?
    let participants: [String]
    let sha256: String?
    let audioFiles: [String]
    let durationSeconds: Double
    let startedAt: String
    let engine: String
    let costUsd: Double
    let micOnlyFallback: Bool
    let wikiPath: String?

    var id: String { meetingId }

    enum CodingKeys: String, CodingKey {
        case meetingId, title, mode, visibility, sourceApp, participants, sha256
        case audioFiles, durationSeconds, startedAt, engine, costUsd, micOnlyFallback, wikiPath
    }

    init(
        meetingId: String,
        title: String,
        mode: MeetingCaptureMode = .offline,
        visibility: MeetingVisibility = .work,
        sourceApp: String? = nil,
        participants: [String] = [],
        sha256: String? = nil,
        audioFiles: [String] = [],
        durationSeconds: Double = 0,
        startedAt: String = "",
        engine: String = "local",
        costUsd: Double = 0,
        micOnlyFallback: Bool = false,
        wikiPath: String? = nil
    ) {
        self.meetingId = meetingId
        self.title = title
        self.mode = mode
        self.visibility = visibility
        self.sourceApp = sourceApp
        self.participants = participants
        self.sha256 = sha256
        self.audioFiles = audioFiles
        self.durationSeconds = durationSeconds
        self.startedAt = startedAt
        self.engine = engine
        self.costUsd = costUsd
        self.micOnlyFallback = micOnlyFallback
        self.wikiPath = wikiPath
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        meetingId = try c.decode(String.self, forKey: .meetingId)
        title = try c.decodeIfPresent(String.self, forKey: .title) ?? meetingId
        mode = try c.decodeIfPresent(MeetingCaptureMode.self, forKey: .mode) ?? .offline
        visibility = try c.decodeIfPresent(MeetingVisibility.self, forKey: .visibility) ?? .work
        sourceApp = try c.decodeIfPresent(String.self, forKey: .sourceApp)
        participants = try c.decodeIfPresent([String].self, forKey: .participants) ?? []
        sha256 = try c.decodeIfPresent(String.self, forKey: .sha256)
        audioFiles = try c.decodeIfPresent([String].self, forKey: .audioFiles) ?? []
        durationSeconds = try c.decodeIfPresent(Double.self, forKey: .durationSeconds) ?? 0
        startedAt = try c.decodeIfPresent(String.self, forKey: .startedAt) ?? ""
        engine = try c.decodeIfPresent(String.self, forKey: .engine) ?? "local"
        costUsd = try c.decodeIfPresent(Double.self, forKey: .costUsd) ?? 0
        micOnlyFallback = try c.decodeIfPresent(Bool.self, forKey: .micOnlyFallback) ?? false
        wikiPath = try c.decodeIfPresent(String.self, forKey: .wikiPath)
    }
}

struct MeetingPendingUpload: Codable, Equatable, Identifiable, Sendable {
    let id: UUID
    let createdAt: Date
    var metadata: MeetingUploadMetadata
    let chunkPaths: [String]
    var sessionDirectoryPath: String?
    var workspaceBaseURL: String?
    var lastError: String?

    init(
        id: UUID = UUID(),
        createdAt: Date = .now,
        metadata: MeetingUploadMetadata,
        chunkPaths: [String],
        sessionDirectoryPath: String? = nil,
        workspaceBaseURL: String? = nil,
        lastError: String? = nil
    ) {
        self.id = id
        self.createdAt = createdAt
        self.metadata = metadata
        self.chunkPaths = chunkPaths
        self.sessionDirectoryPath = sessionDirectoryPath
        self.workspaceBaseURL = workspaceBaseURL
        self.lastError = lastError
    }
}

enum MeetingProcessingStage: Equatable, Sendable {
    case preparing
    case quoting
    case awaitingUploadConfirmation(estimatedUSD: Double)
    case uploading

    var label: String {
        switch self {
        case .preparing: "Preparing M4A audio…"
        case .quoting: "Estimating transcription cost…"
        case .awaitingUploadConfirmation(let usd):
            String(format: "Estimated cost: ~$%.3f USD", usd)
        case .uploading: "Uploading to workspace…"
        }
    }
}

enum MeetingRecorderState: Equatable, Sendable {
    case idle
    case recording(startedAt: Date, paused: Bool)
    case processing(MeetingProcessingStage)
    case completed(MeetingUploadReceipt)
    case failed(String)

    var isRecording: Bool {
        if case .recording = self { return true }
        return false
    }

    var isPaused: Bool {
        if case .recording(_, let paused) = self { return paused }
        return false
    }

    var isBusy: Bool {
        switch self {
        case .recording, .processing: true
        case .idle, .completed, .failed: false
        }
    }
}

enum MeetingQuickAction: String, CaseIterable, Identifiable, Sendable {
    case sendToBot
    case actionPlan
    case createTodos

    var id: String { rawValue }

    var label: String {
        switch self {
        case .sendToBot: "Send to Bot"
        case .actionPlan: "Action Plan"
        case .createTodos: "Create Todos"
        }
    }

    var systemImage: String {
        switch self {
        case .sendToBot: "paperplane.fill"
        case .actionPlan: "list.bullet.clipboard"
        case .createTodos: "checklist"
        }
    }
}

enum MeetingQuickActionPromptBuilder {
    static func buildPrompt(action: MeetingQuickAction, receipt: MeetingUploadReceipt) -> String {
        var lines = [
            "Meeting: \"\(receipt.title)\" (id: \(receipt.meetingId))",
            "Note: \(receipt.wikiPath) · Project: \(receipt.project) · Duration: \(receipt.durationMin)m"
        ]
        if receipt.visibility == .work {
            let trimmedSummary = receipt.summary.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedSummary.isEmpty {
                lines.append("Summary: \(trimmedSummary)")
            }
            if !receipt.actionItems.isEmpty {
                let preview = receipt.actionItems.prefix(4).joined(separator: "; ")
                lines.append("Extracted action items: \(preview)")
            }
        }
        lines.append("")
        lines.append(instruction(for: action, visibility: receipt.visibility))
        return lines.joined(separator: "\n")
    }

    static func buildPrompt(action: MeetingQuickAction, meeting: RecentMeetingItem) -> String {
        var details = [
            "id: \(meeting.meetingId)",
            "project: \(meeting.visibility.targetProject)"
        ]
        if meeting.durationSeconds > 0 {
            details.append("duration: \(MeetingTimeFormatter.compactDuration(meeting.durationSeconds))")
        }
        if !meeting.startedAt.isEmpty {
            details.append("started: \(meeting.startedAt)")
        }
        var lines = [
            "Meeting: \"\(meeting.title)\" (\(details.joined(separator: ", ")))"
        ]
        if let wikiPath = meeting.wikiPath, !wikiPath.isEmpty {
            lines.append("Note: \(wikiPath)")
        }
        lines.append("")
        lines.append(instruction(for: action, visibility: meeting.visibility))
        return lines.joined(separator: "\n")
    }

    private static func instruction(for action: MeetingQuickAction, visibility: MeetingVisibility) -> String {
        let scopeNote = visibility == .personal
            ? "Keep personal meeting context scoped to second-brain-personal."
            : "Reference the ingested meeting note in second-brain."
        switch action {
        case .sendToBot:
            return "Please review this ingested meeting, summarize the key takeaways, and highlight anything that needs follow-up. \(scopeNote)"
        case .actionPlan:
            return "Please review this ingested meeting and draft a concise action plan with owners, priorities, and next steps. \(scopeNote)"
        case .createTodos:
            return "Please review this ingested meeting and extract concrete todos / follow-up tasks I should track. Wait for my confirmation before executing external side effects. \(scopeNote)"
        }
    }
}
