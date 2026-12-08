import Foundation

/// Abstracts uploading a compressed meeting recording to the connected SwarmHub workspace server.
protocol MeetingUploading: Sendable {
    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL]
    ) async throws -> MeetingUploadReceipt

    func quoteMeeting(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) async -> Double
}

struct MeetingQuoteResponse: Decodable, Sendable {
    let engine: String
    let estimatedUsd: Double
    let source: String
}

/// Multipart upload builder & client targeting `HerdrWorkspace` (`/api/meetings/upload`, `/api/meetings/quote`).
struct HerdrMeetingUploadClient: MeetingUploading, Sendable {
    let clientProvider: @Sendable () async throws -> HerdrClient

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
            let client = try await clientProvider()
            let response: MeetingQuoteResponse = try await client.post(
                "/api/meetings/quote",
                [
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
        let client = try await clientProvider()
        let boundary = "SwarmHubMeeting-\(UUID().uuidString)"
        let body = try Self.buildMultipartBody(metadata: metadata, chunkURLs: chunkURLs, boundary: boundary)
        var req = try client.request("/api/meetings/upload", method: "POST", body: nil, timeout: 1200)
        req.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        req.httpBody = body
        return try await client.send(req)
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
            let filename = url.lastPathComponent.isEmpty ? "audio-\(index + 1).m4a" : url.lastPathComponent
            append("--\(boundary)\r\n")
            append("Content-Disposition: form-data; name=\"\(fieldName)\"; filename=\"\(filename)\"\r\n")
            append("Content-Type: audio/mp4\r\n\r\n")
            out.append(data)
            append("\r\n")
        }

        append("--\(boundary)--\r\n")
        return out
    }
}

/// Persists offline/failed meeting uploads on disk so recordings survive disconnects and can be retried.
final class PendingMeetingStore: @unchecked Sendable {
    let rootDirectory: URL
    private var manifestURL: URL { rootDirectory.appendingPathComponent("pending-uploads.json") }

    init(rootDirectory: URL) {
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
        guard let data = try? Data(contentsOf: manifestURL) else { return [] }
        return (try? JSONDecoder().decode([MeetingPendingUpload].self, from: data)) ?? []
    }

    func saveAll(_ items: [MeetingPendingUpload]) {
        try? FileManager.default.createDirectory(at: rootDirectory, withIntermediateDirectories: true)
        guard let data = try? JSONEncoder().encode(items) else { return }
        try? data.write(to: manifestURL, options: .atomic)
    }

    func enqueue(_ item: MeetingPendingUpload) {
        var current = loadAll().filter { $0.id != item.id }
        current.append(item)
        saveAll(current)
    }

    func remove(id: UUID) {
        let remaining = loadAll().filter { $0.id != id }
        saveAll(remaining)
    }

    /// Removes the session's local recording directory (`capture.caf`, WAVs, M4A chunks) after
    /// a confirmed upload so multi-GB raw audio and Personal recordings are not left on disk.
    func cleanupRecordingFiles(for item: MeetingPendingUpload) {
        let fm = FileManager.default
        let rootStd = rootDirectory.standardizedFileURL

        if let sessionPath = item.sessionDirectoryPath, !sessionPath.isEmpty {
            let sessionURL = URL(fileURLWithPath: sessionPath).standardizedFileURL
            if sessionURL != rootStd {
                try? fm.removeItem(at: sessionURL)
                return
            }
        }

        let paths = item.chunkPaths + [item.leftChannelPath, item.rightChannelPath].compactMap { $0 }
        for path in paths {
            let fileURL = URL(fileURLWithPath: path).standardizedFileURL
            try? fm.removeItem(at: fileURL)
            let parent = fileURL.deletingLastPathComponent().standardizedFileURL
            if parent != rootStd && parent.deletingLastPathComponent().standardizedFileURL == rootStd {
                try? fm.removeItem(at: parent)
            }
        }
    }
}
