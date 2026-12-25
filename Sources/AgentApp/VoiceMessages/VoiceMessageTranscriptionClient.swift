import Foundation

struct VoiceTranscriptionResponse: Decodable, Equatable, Sendable {
    let text: String
    let language: String?
    let durationMs: Double

    enum CodingKeys: String, CodingKey {
        case text
        case language
        case durationMs = "duration_ms"
    }

    init(text: String, language: String? = nil, durationMs: Double = 0) {
        self.text = text
        self.language = language
        self.durationMs = durationMs
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.text = try container.decode(String.self, forKey: .text)
        self.language = try container.decodeIfPresent(String.self, forKey: .language)
        self.durationMs = (try? container.decodeIfPresent(Double.self, forKey: .durationMs)) ?? 0
    }
}

enum VoiceTranscriptionError: LocalizedError, Equatable, Sendable {
    case voiceNotConfigured
    case voiceBusy
    case transcriptionFailed(String?)
    case transcriptionTimeout
    case invalidAudio(String?)
    case serverUnreachable
    case unsupportedServer
    case unauthorized
    case fileTooLarge(maxBytes: Int)
    case emptyTranscript
    case serverError(String)

    var errorDescription: String? {
        switch self {
        case .voiceNotConfigured:
            L10n.tr("Voice transcription is not configured on this workspace server.")
        case .voiceBusy:
            L10n.tr("Voice transcription is busy right now. Wait a moment and retry.")
        case .transcriptionFailed(let detail):
            if let detail, !detail.isEmpty {
                detail
            } else {
                L10n.tr("Voice transcription failed on the workspace server. Retry to try again.")
            }
        case .transcriptionTimeout:
            L10n.tr("Voice transcription timed out. Retry to try again.")
        case .invalidAudio(let detail):
            if let detail, !detail.isEmpty {
                detail
            } else {
                L10n.tr("The recorded audio could not be transcribed.")
            }
        case .serverUnreachable:
            L10n.tr("Could not reach the workspace server. Check your connection and try again.")
        case .unsupportedServer:
            L10n.tr("This workspace server does not support voice messages yet. Update the server and try again.")
        case .unauthorized:
            L10n.tr("The workspace server rejected the access key. Check Settings → Servers and try again.")
        case .fileTooLarge(let maxBytes):
            L10n.tr(
                "The recording is too large to upload (maximum %@).",
                ByteCountFormatter.string(fromByteCount: Int64(maxBytes), countStyle: .binary)
            )
        case .emptyTranscript:
            L10n.tr("No speech was detected in the recording.")
        case .serverError(let message):
            message
        }
    }
}

protocol VoiceMessageTranscribing: Sendable {
    func transcribe(
        audioURL: URL,
        durationSeconds: TimeInterval?,
        for target: VoiceMessageTarget
    ) async throws -> VoiceTranscriptionResponse
}

extension VoiceMessageTranscribing {
    func transcribe(audioURL: URL, for target: VoiceMessageTarget) async throws -> VoiceTranscriptionResponse {
        try await transcribe(audioURL: audioURL, durationSeconds: nil, for: target)
    }
}

/// Uploads a recorded voice message (`m4a` or `wav`) to `POST /api/voice/transcribe` using the
/// workspace server's Bearer token and decodes the immediate transcript response.
struct HerdrVoiceTranscriptionClient: VoiceMessageTranscribing, Sendable {
    static let endpointPath = "/api/voice/transcribe"
    static let requestTimeout: TimeInterval = 170
    /// Server limit: 10 MiB per transcription request.
    static let defaultMaxUploadBytes: Int = 10 * 1024 * 1024

    let maxUploadBytes: Int
    let clientProvider: @Sendable (VoiceMessageTarget) async throws -> HerdrClient

    init(
        maxUploadBytes: Int = HerdrVoiceTranscriptionClient.defaultMaxUploadBytes,
        clientProvider: @escaping @Sendable (VoiceMessageTarget) async throws -> HerdrClient
    ) {
        self.maxUploadBytes = max(1, maxUploadBytes)
        self.clientProvider = clientProvider
    }

    private struct APIErrorBody: Decodable {
        let error: String?
        let message: String?
        let code: String?
        let kind: String?
    }

    func transcribe(
        audioURL: URL,
        durationSeconds: TimeInterval? = nil,
        for target: VoiceMessageTarget
    ) async throws -> VoiceTranscriptionResponse {
        let boundary = "SwarmHubVoice-\(UUID().uuidString)"
        let body = try Self.buildMultipartBody(
            audioURL: audioURL,
            boundary: boundary,
            durationSeconds: durationSeconds,
            maxUploadBytes: maxUploadBytes
        )

        let client: HerdrClient
        do {
            client = try await clientProvider(target)
        } catch {
            throw Self.mapTransportError(error)
        }

        var req: URLRequest
        do {
            req = try client.request(Self.endpointPath, method: "POST", body: nil, timeout: Self.requestTimeout)
        } catch {
            throw Self.mapTransportError(error)
        }
        req.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        req.httpBody = body

        let data: Data
        let status: Int
        do {
            (data, status) = try await client.raw(req)
        } catch {
            throw Self.mapTransportError(error)
        }

        if (200..<300).contains(status) {
            do {
                return try JSONDecoder().decode(VoiceTranscriptionResponse.self, from: data)
            } catch {
                throw VoiceTranscriptionError.serverError(
                    L10n.tr("The workspace server returned an unexpected voice transcription response.")
                )
            }
        }

        throw Self.mapHTTPFailure(status: status, body: data, maxUploadBytes: maxUploadBytes)
    }

    static func buildMultipartBody(
        audioURL: URL,
        boundary: String,
        durationSeconds: TimeInterval? = nil,
        maxUploadBytes: Int = HerdrVoiceTranscriptionClient.defaultMaxUploadBytes
    ) throws -> Data {
        let limit = max(1, maxUploadBytes)
        if let fileSize = try? audioURL.resourceValues(forKeys: [.fileSizeKey]).fileSize,
           fileSize > limit {
            throw VoiceTranscriptionError.fileTooLarge(maxBytes: limit)
        }
        let audioData = try Data(contentsOf: audioURL)
        if audioData.count > limit {
            throw VoiceTranscriptionError.fileTooLarge(maxBytes: limit)
        }
        let ext = audioURL.pathExtension.lowercased()
        let contentType: String
        let defaultFilename: String
        switch ext {
        case "wav":
            contentType = "audio/wav"
            defaultFilename = "audio.wav"
        default:
            contentType = "audio/mp4"
            defaultFilename = "audio.m4a"
        }
        let filename = audioURL.lastPathComponent.isEmpty ? defaultFilename : audioURL.lastPathComponent

        var out = Data()
        func append(_ string: String) { out.append(Data(string.utf8)) }
        if let durationSeconds, durationSeconds.isFinite, durationSeconds > 0 {
            let formatted = String(format: "%.2f", locale: Locale(identifier: "en_US_POSIX"), durationSeconds)
            append("--\(boundary)\r\n")
            append("Content-Disposition: form-data; name=\"duration_seconds\"\r\n\r\n")
            append("\(formatted)\r\n")
        }
        append("--\(boundary)\r\n")
        append("Content-Disposition: form-data; name=\"audio\"; filename=\"\(filename)\"\r\n")
        append("Content-Type: \(contentType)\r\n\r\n")
        out.append(audioData)
        append("\r\n")
        append("--\(boundary)--\r\n")
        return out
    }

    static func mapHTTPFailure(
        status: Int,
        body: Data,
        maxUploadBytes: Int = HerdrVoiceTranscriptionClient.defaultMaxUploadBytes
    ) -> VoiceTranscriptionError {
        let parsed = try? JSONDecoder().decode(APIErrorBody.self, from: body)
        let errorCode = (parsed?.code ?? parsed?.kind)?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let detail = (parsed?.error ?? parsed?.message)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let nonEmptyDetail = (detail?.isEmpty == false) ? detail : nil

        // Decide by server error code before falling back to HTTP status.
        if let errorCode, !errorCode.isEmpty {
            switch errorCode {
            case "voice_not_configured":
                return .voiceNotConfigured
            case "voice_busy":
                return .voiceBusy
            case "transcription_failed":
                return .transcriptionFailed(nonEmptyDetail)
            case "transcription_timeout":
                return .transcriptionTimeout
            case "payload_too_large":
                return .fileTooLarge(maxBytes: max(1, maxUploadBytes))
            case "invalid_audio":
                return .invalidAudio(nonEmptyDetail)
            default:
                break
            }
        }

        if status == 413 {
            return .fileTooLarge(maxBytes: max(1, maxUploadBytes))
        }
        if status == 429 {
            return .voiceBusy
        }
        if status == 404 || status == 405 {
            return .unsupportedServer
        }
        if status == 401 {
            return .unauthorized
        }
        if status == 0 || status == 502 || status == 503 || status == 504 {
            return .serverUnreachable
        }
        if let nonEmptyDetail {
            return .serverError(nonEmptyDetail)
        }
        return .serverError(L10n.tr("Voice transcription failed (HTTP %lld).", Int64(status)))
    }

    static func mapTransportError(_ error: Error) -> VoiceTranscriptionError {
        if let voiceError = error as? VoiceTranscriptionError {
            return voiceError
        }
        if let failure = error as? HerdrClient.Failure {
            switch failure {
            case .unauthorized:
                return .unauthorized
            case .http(let status, let message):
                if status == 413 { return .fileTooLarge(maxBytes: defaultMaxUploadBytes) }
                if status == 429 { return .voiceBusy }
                if status == 404 || status == 405 { return .unsupportedServer }
                if status == 502 || status == 503 || status == 504 { return .serverUnreachable }
                return .serverError(message)
            case .invalidURL, .refusedHost:
                return .serverUnreachable
            default:
                return .serverError(failure.localizedDescription)
            }
        }
        if error is URLError || error is HerdrTunnel.Failure || HerdrClient.canResumeRead(after: error) {
            return .serverUnreachable
        }
        let nsError = error as NSError
        if nsError.domain == NSURLErrorDomain {
            return .serverUnreachable
        }
        return .serverError(error.localizedDescription)
    }
}
