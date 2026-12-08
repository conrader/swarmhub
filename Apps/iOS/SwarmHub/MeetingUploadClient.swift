import Foundation

protocol MeetingUploading: Sendable {
    func quoteMeeting(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) async -> Double

    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL]
    ) async throws -> MeetingUploadReceipt

    func listMeetings() async throws -> [RecentMeetingItem]
}

/// Multipart upload, quote, and recent meetings client targeting `HerdrWorkspace`
/// (`/api/meetings/upload`, `/api/meetings/quote`, `/api/meetings`).
struct HerdrMeetingUploadClient: MeetingUploading, Sendable {
    let apiProvider: @Sendable @MainActor () -> WorkspaceAPI?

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
        chunkURLs: [URL]
    ) async throws -> MeetingUploadReceipt {
        guard let api = await apiProvider() else {
            throw WorkspaceAPI.Failure.unreachable("Connect to your SwarmHub server first.")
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
        boundary: String
    ) throws -> Data {
        let metaData = try JSONEncoder().encode(metadata)
        var out = Data()
        func append(_ s: String) { out.append(Data(s.utf8)) }

        append("--\(boundary)\r\n")
        append("Content-Disposition: form-data; name=\"meta\"\r\n")
        append("Content-Type: application/json; charset=utf-8\r\n\r\n")
        out.append(metaData)
        append("\r\n")

        for (index, url) in chunkURLs.enumerated() {
            let data = try Data(contentsOf: url)
            let fieldName = index == 0 ? "audio" : "audio_\(index)"
            let rawName = url.lastPathComponent.isEmpty ? "audio-\(index + 1).m4a" : url.lastPathComponent
            let filename = sanitizeFilename(rawName)
            append("--\(boundary)\r\n")
            append("Content-Disposition: form-data; name=\"\(fieldName)\"; filename=\"\(filename)\"\r\n")
            append("Content-Type: audio/mp4\r\n\r\n")
            out.append(data)
            append("\r\n")
        }

        append("--\(boundary)--\r\n")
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

    func saveAll(_ items: [MeetingPendingUpload]) {
        lock.withLock { saveAllUnlocked(items) }
    }

    func enqueue(_ item: MeetingPendingUpload) {
        lock.withLock {
            var current = loadAllUnlocked().filter { $0.id != item.id }
            current.append(item)
            saveAllUnlocked(current)
        }
    }

    func remove(id: UUID) {
        lock.withLock {
            let remaining = loadAllUnlocked().filter { $0.id != id }
            saveAllUnlocked(remaining)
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

    private func saveAllUnlocked(_ items: [MeetingPendingUpload]) {
        try? FileManager.default.createDirectory(at: rootDirectory, withIntermediateDirectories: true)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        var dirURL = rootDirectory
        try? dirURL.setResourceValues(values)
        guard let data = try? JSONEncoder().encode(items) else { return }
        try? data.write(to: manifestURL, options: .atomic)
    }
}
