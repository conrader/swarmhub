import Foundation

enum MeetingUploadError: LocalizedError, Equatable {
    case payloadTooLarge(actualBytes: Int64, maxBytes: Int64)
    case workspaceMismatch(expected: String, actual: String)
    case workspaceNotPaired

    var errorDescription: String? {
        switch self {
        case .payloadTooLarge(let actualBytes, let maxBytes):
            let actualMiB = Double(actualBytes) / (1024 * 1024)
            let maxMiB = maxBytes / (1024 * 1024)
            return String(
                format: "Recording is %.1f MiB, which exceeds the %lld MiB server upload limit. Your local audio files were kept.",
                actualMiB,
                maxMiB
            )
        case .workspaceMismatch(let expected, let actual):
            return "Recording belongs to \(MeetingWorkspaceIdentity.displayName(for: expected)), not the currently paired workspace (\(MeetingWorkspaceIdentity.displayName(for: actual)))."
        case .workspaceNotPaired:
            return "Connect to your SwarmHub server first."
        }
    }
}

protocol MeetingUploading: Sendable {
    @MainActor
    func currentWorkspaceBaseURL() -> String?

    func quoteMeeting(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) async -> Double

    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL],
        expectedWorkspaceBaseURL: String?
    ) async throws -> MeetingUploadReceipt

    func listMeetings() async throws -> [RecentMeetingItem]
}

extension MeetingUploading {
    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL]
    ) async throws -> MeetingUploadReceipt {
        try await uploadMeeting(metadata: metadata, chunkURLs: chunkURLs, expectedWorkspaceBaseURL: nil)
    }
}

/// Multipart upload, quote, and recent meetings client targeting `HerdrWorkspace`
/// (`/api/meetings/upload`, `/api/meetings/quote`, `/api/meetings`).
struct HerdrMeetingUploadClient: MeetingUploading, Sendable {
    /// Matches HerdrWorkspace's 128 MiB multipart body ceiling.
    static let maxMultipartBytes: Int64 = 128 * 1024 * 1024

    let apiProvider: @Sendable @MainActor () -> WorkspaceAPI?

    @MainActor
    func currentWorkspaceBaseURL() -> String? {
        apiProvider().map { MeetingWorkspaceIdentity.key(for: $0.base) }
    }

    func quoteMeeting(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) async -> Double {
        let localEstimate = MeetingPriceEstimate.estimatedUSD(
            durationSeconds: durationSeconds,
            engine: engine,
            diarize: diarize
        )
        guard engine == .deAPI else { return 0.0 }
        do {
            guard let api = await apiProvider() else { return localEstimate }
            let response: MeetingQuoteResponse = try await api.post(
                "/api/meetings/quote",
                json: [
                    "duration_seconds": max(0, durationSeconds),
                    "engine": engine.rawValue,
                    "diarize": diarize,
                ],
                timeout: 15
            )
            return response.estimatedUsd.isFinite && response.estimatedUsd >= 0
                ? response.estimatedUsd
                : localEstimate
        } catch {
            return localEstimate
        }
    }

    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL],
        expectedWorkspaceBaseURL: String? = nil
    ) async throws -> MeetingUploadReceipt {
        guard let api = await apiProvider() else {
            throw WorkspaceAPI.Failure.unreachable("Connect to your SwarmHub server first.")
        }
        let actualWorkspace = MeetingWorkspaceIdentity.key(for: api.base)
        if let expectedWorkspaceBaseURL, !expectedWorkspaceBaseURL.isEmpty, expectedWorkspaceBaseURL != actualWorkspace {
            throw MeetingUploadError.workspaceMismatch(expected: expectedWorkspaceBaseURL, actual: actualWorkspace)
        }
        let boundary = "SwarmHubMeeting-\(UUID().uuidString)"
        let body = try Self.buildMultipartBody(metadata: metadata, chunkURLs: chunkURLs, boundary: boundary)
        var req = api.request("/api/meetings/upload", method: "POST", body: nil, timeout: 1200)
        req.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        req.httpBody = body
        return try await api.send(req, as: MeetingUploadReceipt.self)
    }

    func listMeetings() async throws -> [RecentMeetingItem] {
        guard let api = await apiProvider() else {
            throw WorkspaceAPI.Failure.unreachable("Connect to your SwarmHub server first.")
        }
        let response: RecentMeetingsResponse = try await api.get("/api/meetings", timeout: 20)
        return response.meetings
    }

    static func buildMultipartBody(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL],
        boundary: String,
        maxBytes: Int64 = HerdrMeetingUploadClient.maxMultipartBytes
    ) throws -> Data {
        let metaData = try JSONEncoder().encode(metadata)
        let metaHeader = Data(
            ("--\(boundary)\r\n" +
             "Content-Disposition: form-data; name=\"meta\"\r\n" +
             "Content-Type: application/json; charset=utf-8\r\n\r\n").utf8
        )
        let crlf = Data("\r\n".utf8)
        let closing = Data("--\(boundary)--\r\n".utf8)

        struct PlannedChunk {
            let url: URL
            let header: Data
            let fileBytes: Int64
        }

        let fm = FileManager.default
        var plannedChunks: [PlannedChunk] = []
        plannedChunks.reserveCapacity(chunkURLs.count)

        var totalBytes: Int64 = Int64(metaHeader.count + metaData.count + crlf.count + closing.count)
        for (index, url) in chunkURLs.enumerated() {
            let attrs = try fm.attributesOfItem(atPath: url.path)
            let fileBytes = (attrs[.size] as? NSNumber)?.int64Value ?? 0
            let fieldName = index == 0 ? "audio" : "audio_\(index)"
            let rawName = url.lastPathComponent.isEmpty ? "audio-\(index + 1).m4a" : url.lastPathComponent
            let filename = sanitizeFilename(rawName)
            let header = Data(
                ("--\(boundary)\r\n" +
                 "Content-Disposition: form-data; name=\"\(fieldName)\"; filename=\"\(filename)\"\r\n" +
                 "Content-Type: audio/mp4\r\n\r\n").utf8
            )
            totalBytes += Int64(header.count) + fileBytes + Int64(crlf.count)
            plannedChunks.append(PlannedChunk(url: url, header: header, fileBytes: fileBytes))
        }

        if totalBytes > maxBytes {
            throw MeetingUploadError.payloadTooLarge(actualBytes: totalBytes, maxBytes: maxBytes)
        }

        var out = Data()
        out.reserveCapacity(Int(totalBytes))
        out.append(metaHeader)
        out.append(metaData)
        out.append(crlf)

        for chunk in plannedChunks {
            let data = try Data(contentsOf: chunk.url)
            out.append(chunk.header)
            out.append(data)
            out.append(crlf)
        }

        out.append(closing)
        return out
    }

    private static func sanitizeFilename(_ name: String) -> String {
        let cleaned = name
            .replacingOccurrences(of: "\"", with: "")
            .replacingOccurrences(of: "\r", with: "")
            .replacingOccurrences(of: "\n", with: "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return cleaned.isEmpty ? "audio.m4a" : cleaned
    }
}

/// Persists offline/failed meeting uploads in Application Support so recordings survive app restarts and backgrounding.
final class PendingMeetingStore: @unchecked Sendable {
    let rootDirectory: URL
    private let lock = NSLock()
    private var manifestURL: URL { rootDirectory.appendingPathComponent("pending-uploads.json") }

    init(rootDirectory: URL = PendingMeetingStore.defaultDirectory()) {
        self.rootDirectory = rootDirectory
    }

    static func defaultDirectory() -> URL {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return appSupport
            .appendingPathComponent("SwarmHub", isDirectory: true)
            .appendingPathComponent("MeetingRecordings", isDirectory: true)
    }

    func loadAll() -> [MeetingPendingUpload] {
        lock.withLock { loadAllUnlocked() }
    }

    func saveAll(_ items: [MeetingPendingUpload]) throws {
        try lock.withLock { try saveAllUnlocked(items) }
    }

    func enqueue(_ item: MeetingPendingUpload) throws {
        try lock.withLock {
            var current = try loadAllForMutationUnlocked().filter { $0.id != item.id }
            current.append(item)
            try saveAllUnlocked(current)
        }
    }

    func remove(id: UUID) throws {
        try lock.withLock {
            let remaining = try loadAllForMutationUnlocked().filter { $0.id != id }
            try saveAllUnlocked(remaining)
        }
    }

    func cleanupRecordingFiles(for item: MeetingPendingUpload) {
        let fm = FileManager.default
        let rootStd = rootDirectory.standardizedFileURL

        if let sessionPath = item.sessionDirectoryPath, !sessionPath.isEmpty {
            let sessionURL = URL(fileURLWithPath: sessionPath).standardizedFileURL
            if sessionURL != rootStd && sessionURL.path.hasPrefix(rootStd.path) {
                try? fm.removeItem(at: sessionURL)
                return
            }
        }

        for path in item.chunkPaths {
            let fileURL = URL(fileURLWithPath: path).standardizedFileURL
            if fileURL.path.hasPrefix(rootStd.path) {
                try? fm.removeItem(at: fileURL)
                let parent = fileURL.deletingLastPathComponent().standardizedFileURL
                if parent != rootStd && parent.deletingLastPathComponent().standardizedFileURL == rootStd {
                    try? fm.removeItem(at: parent)
                }
            }
        }
    }

    private func loadAllUnlocked() -> [MeetingPendingUpload] {
        guard let data = try? Data(contentsOf: manifestURL) else { return [] }
        return (try? JSONDecoder().decode([MeetingPendingUpload].self, from: data)) ?? []
    }

    private func loadAllForMutationUnlocked() throws -> [MeetingPendingUpload] {
        guard FileManager.default.fileExists(atPath: manifestURL.path) else { return [] }
        let data = try Data(contentsOf: manifestURL)
        return try JSONDecoder().decode([MeetingPendingUpload].self, from: data)
    }

    private func saveAllUnlocked(_ items: [MeetingPendingUpload]) throws {
        try FileManager.default.createDirectory(at: rootDirectory, withIntermediateDirectories: true)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        var dirURL = rootDirectory
        try? dirURL.setResourceValues(values)
        let data = try JSONEncoder().encode(items)
        try data.write(to: manifestURL, options: .atomic)
    }
}
