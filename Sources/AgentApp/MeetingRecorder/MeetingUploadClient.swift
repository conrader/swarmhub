import Foundation

/// Abstracts uploading a compressed meeting recording and fetching recent ingested meetings
/// from the connected SwarmHub workspace server.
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

    func fetchRecentMeetings() async throws -> [MeetingRemoteSummary]
}

extension MeetingUploading {
    func fetchRecentMeetings() async throws -> [MeetingRemoteSummary] { [] }
}

struct MeetingQuoteResponse: Decodable, Sendable {
    let engine: String
    let estimatedUsd: Double
    let source: String
}

struct MeetingListResponse: Decodable, Sendable {
    let meetings: [MeetingRemoteSummary]?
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

    func fetchRecentMeetings() async throws -> [MeetingRemoteSummary] {
        let client = try await clientProvider()
        let response: MeetingListResponse = try await client.get("/api/meetings", timeout: 15)
        return response.meetings ?? []
    }

    static func decodeRecentMeetings(from data: Data, convertFromSnakeCase: Bool = false) throws -> [MeetingRemoteSummary] {
        let decoder = JSONDecoder()
        if convertFromSnakeCase {
            decoder.keyDecodingStrategy = .convertFromSnakeCase
        }
        if let envelope = try? decoder.decode(MeetingListResponse.self, from: data),
           let meetings = envelope.meetings {
            return meetings
        }
        return try decoder.decode([MeetingRemoteSummary].self, from: data)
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

    func saveAll(_ items: [MeetingPendingUpload]) throws {
        try FileManager.default.createDirectory(at: rootDirectory, withIntermediateDirectories: true)
        let data = try JSONEncoder().encode(items)
        try data.write(to: manifestURL, options: .atomic)
    }

    func enqueue(_ item: MeetingPendingUpload) throws {
        var current = loadAll().filter { $0.id != item.id }
        current.append(item)
        try saveAll(current)
    }

    func remove(id: UUID) throws {
        let remaining = loadAll().filter { $0.id != id }
        try saveAll(remaining)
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

    /// Scans `rootDirectory` for untracked `.caf` / `.m4a` recordings (e.g. interrupted capture sessions
    /// that never reached `pending-uploads.json`) so the user can recover and upload them in one click.
    func scanOrphanRecordings(excludingDirectories: Set<URL> = []) -> [MeetingOrphanRecording] {
        let fm = FileManager.default
        let rootStd = rootDirectory.standardizedFileURL
        guard fm.fileExists(atPath: rootStd.path) else { return [] }

        let tracked = loadAll()
        var trackedDirs = Set(excludingDirectories.map(\.standardizedFileURL))
        var trackedFiles: Set<URL> = []

        for item in tracked {
            if let sessionPath = item.sessionDirectoryPath, !sessionPath.isEmpty {
                trackedDirs.insert(URL(fileURLWithPath: sessionPath).standardizedFileURL)
            }
            for path in item.chunkPaths + [item.leftChannelPath, item.rightChannelPath].compactMap({ $0 }) {
                let fileURL = URL(fileURLWithPath: path).standardizedFileURL
                trackedFiles.insert(fileURL)
                let parent = fileURL.deletingLastPathComponent().standardizedFileURL
                if parent != rootStd {
                    trackedDirs.insert(parent)
                }
            }
        }

        let keys: [URLResourceKey] = [.isDirectoryKey, .fileSizeKey, .creationDateKey, .contentModificationDateKey]
        guard let entries = try? fm.contentsOfDirectory(
            at: rootStd,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles]
        ) else {
            return []
        }

        let dateFmt = DateFormatter()
        dateFmt.dateFormat = "yyyy-MM-dd HH:mm"

        var orphans: [MeetingOrphanRecording] = []
        for entry in entries {
            let std = entry.standardizedFileURL
            if std.lastPathComponent == "voice-memos" { continue }
            let values = try? std.resourceValues(forKeys: Set(keys))
            if values?.isDirectory == true {
                guard !trackedDirs.contains(std) else { continue }
                guard let children = try? fm.contentsOfDirectory(
                    at: std,
                    includingPropertiesForKeys: keys,
                    options: [.skipsHiddenFiles]
                ) else { continue }

                var cafCandidates: [URL] = []
                var m4aCandidates: [URL] = []
                var sizesByPath: [String: Int64] = [:]
                var datesByPath: [String: Date] = [:]

                for child in children {
                    let childStd = child.standardizedFileURL
                    guard !trackedFiles.contains(childStd) else { continue }
                    let childVals = try? childStd.resourceValues(forKeys: Set(keys))
                    guard childVals?.isDirectory != true else { continue }
                    let size = Int64(childVals?.fileSize ?? 0)
                    guard size > 0 else { continue }
                    let ext = childStd.pathExtension.lowercased()
                    if ext == "caf" {
                        cafCandidates.append(childStd)
                    } else if ext == "m4a" {
                        m4aCandidates.append(childStd)
                    } else {
                        continue
                    }
                    sizesByPath[childStd.path] = size
                    datesByPath[childStd.path] = childVals?.contentModificationDate ?? childVals?.creationDate ?? Date()
                }

                cafCandidates.sort { lhs, rhs in
                    if lhs.lastPathComponent == "capture.caf" { return true }
                    if rhs.lastPathComponent == "capture.caf" { return false }
                    return lhs.lastPathComponent < rhs.lastPathComponent
                }
                m4aCandidates.sort { $0.lastPathComponent < $1.lastPathComponent }

                let cafURL = cafCandidates.first
                guard let primary = cafURL ?? m4aCandidates.first else { continue }
                let totalSize = (cafURL.flatMap { sizesByPath[$0.path] } ?? 0)
                    + m4aCandidates.reduce(0) { $0 + (sizesByPath[$1.path] ?? 0) }
                let createdAt = datesByPath[primary.path] ?? Date()
                let title = "Interrupted \(dateFmt.string(from: createdAt))"

                orphans.append(MeetingOrphanRecording(
                    id: std.path,
                    sessionDirectory: std,
                    primaryFileURL: primary,
                    cafURL: cafURL,
                    m4aURLs: m4aCandidates,
                    createdAt: createdAt,
                    fileSizeBytes: totalSize,
                    displayTitle: title
                ))
            } else {
                let ext = std.pathExtension.lowercased()
                guard (ext == "caf" || ext == "m4a"), !trackedFiles.contains(std) else { continue }
                let size = Int64(values?.fileSize ?? 0)
                guard size > 0 else { continue }
                let createdAt = values?.contentModificationDate ?? values?.creationDate ?? Date()
                let baseName = std.deletingPathExtension().lastPathComponent
                orphans.append(MeetingOrphanRecording(
                    id: std.path,
                    sessionDirectory: rootStd,
                    primaryFileURL: std,
                    cafURL: ext == "caf" ? std : nil,
                    m4aURLs: ext == "m4a" ? [std] : [],
                    createdAt: createdAt,
                    fileSizeBytes: size,
                    displayTitle: baseName.isEmpty ? "Interrupted \(dateFmt.string(from: createdAt))" : baseName
                ))
            }
        }

        orphans.sort { $0.createdAt > $1.createdAt }
        return orphans
    }

    func deleteOrphanRecording(_ orphan: MeetingOrphanRecording) {
        let fm = FileManager.default
        let rootStd = rootDirectory.standardizedFileURL
        let sessionStd = orphan.sessionDirectory.standardizedFileURL
        if sessionStd != rootStd {
            try? fm.removeItem(at: sessionStd)
            return
        }
        if let caf = orphan.cafURL {
            try? fm.removeItem(at: caf)
        }
        for url in orphan.m4aURLs {
            try? fm.removeItem(at: url)
        }
    }
}
