import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

enum AttachmentError: LocalizedError, Equatable {
    case unsupported(String), tooLarge(String, String), unreadable(String)
    /// P19 document refusals; messages carry the file name only, never its contents.
    case locked(String), noText(String), copyRestricted(String)
    var errorDescription: String? {
        switch self {
        case .unsupported(let name): "Can’t attach “\(name)”: Supported formats are images, audio, movies, PDF, RTF, DOC, DOCX, XLSX, XLSM, PPTX, CSV, TSV, and other text files up to 200 KB."
        case .tooLarge(let name, let limit): "Can’t attach “\(name)”: it is larger than \(limit)."
        case .unreadable(let name): "Can’t read “\(name)”."
        case .locked(let name): "“\(name)” is password-protected. Remove the password and attach it again."
        case .noText(let name): "No readable text found in “\(name)”."
        case .copyRestricted(let name): "“\(name)” does not allow its text to be copied."
        }
    }
}

/// Turns picked, dropped or pasted files into message attachments. Images become `data:image/...`
/// parts (long edge ≤ 2048 px, data URL ≤ 5 MB); text files ≤ 200 KB are sent inline as a fenced block.
/// Documents are read on the Mac by `prepareAll` (see `AttachmentDocumentReader`).
struct AttachmentEncoder {
    static let maxImageEdge = 2048
    static let maxImageDataURLBytes = 5 * 1024 * 1024
    static let maxTextBytes = 200 * 1024
    /// ImageIO type identifiers passed through without transcoding when within size limits, with their MIME types.
    static let imageTypes: [String: String] = ["public.png": "image/png", "public.jpeg": "image/jpeg", "com.compuserve.gif": "image/gif", "org.webmproject.webp": "image/webp"]

    let directory: URL

    func prepare(fileURL: URL) throws -> ChatAttachment {
        let name = fileURL.lastPathComponent
        let values = try? fileURL.resourceValues(forKeys: [.fileSizeKey])
        let type = UTType(filenameExtension: fileURL.pathExtension)
        if type?.conforms(to: .image) == true {
            guard (values?.fileSize ?? 0) <= 64 * 1024 * 1024, let data = try? Data(contentsOf: fileURL) else { throw AttachmentError.unreadable(name) }
            return try prepare(imageData: data, name: name)
        }
        if let type, type.conforms(to: .movie) || type.conforms(to: .audio) {
            let fallbackMime = (type.conforms(to: .audio) && fileURL.pathExtension.lowercased() == "m4a")
                ? "audio/mp4"
                : "application/octet-stream"
            return try prepareBinaryMedia(fileURL: fileURL, fileSize: values?.fileSize, mime: type.preferredMIMEType ?? fallbackMime, name: name)
        }
        // Documents need the asynchronous reader (`prepareAll`).
        if DocumentKind.detect(fileURL) != nil { throw AttachmentError.unsupported(name) }
        if let size = values?.fileSize, size > Self.maxTextBytes {
            throw type?.conforms(to: .text) == true || type == nil ? AttachmentError.tooLarge(name, "200 KB") : AttachmentError.unsupported(name)
        }
        guard let data = try? Data(contentsOf: fileURL) else { throw AttachmentError.unreadable(name) }
        if CGImageSourceCreateWithData(data as CFData, nil).flatMap(CGImageSourceGetType) != nil { return try prepare(imageData: data, name: name) }
        let text = try Self.textContent(data, name: name)
        return ChatAttachment(id: UUID(), kind: .text, name: name, mimeType: type?.preferredMIMEType ?? "text/plain", byteCount: data.count, text: text)
    }

    /// Every attachment one file yields: images and text exactly as `prepare(fileURL:)`; a document becomes its
    /// text attachment first, then any page images (written under `directory`, removed again on cancellation).
    func prepareAll(fileURL: URL, limits: DocumentLimits = .standard, pageHook: AttachmentDocumentReader.PageHook? = nil) async throws -> [ChatAttachment] {
        try await prepareAllDetailed(fileURL: fileURL, limits: limits, pageHook: pageHook).attachments
    }

    /// `prepareAll` plus the reader's counts (OCR pages, images, copy restriction) for `--probe-attachment`.
    func prepareAllDetailed(fileURL: URL, limits: DocumentLimits = .standard, pageHook: AttachmentDocumentReader.PageHook? = nil) async throws -> (attachments: [ChatAttachment], extraction: DocumentExtraction?) {
        let name = fileURL.lastPathComponent
        if UTType(filenameExtension: fileURL.pathExtension)?.conforms(to: .image) == true { return ([try prepare(fileURL: fileURL)], nil) }
        guard let kind = DocumentKind.detect(fileURL) else { return ([try prepare(fileURL: fileURL)], nil) }
        let size = (try? fileURL.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0
        guard size <= limits.sourceBytes else { throw AttachmentError.tooLarge(name, limits.sourceBytes % 1_048_576 == 0 ? "\(limits.sourceBytes / 1_048_576) MB" : "\(limits.sourceBytes) bytes") }
        let extraction = try AttachmentDocumentReader.read(fileURL, kind: kind, name: name, limits: limits, pageHook: pageHook)
        var result = [ChatAttachment(id: UUID(), kind: .text, name: name, mimeType: kind.mimeType, byteCount: size, text: extraction.text,
                                     pageCount: extraction.pageCount, summary: extraction.summary)]
        let base = (name as NSString).deletingPathExtension
        do {
            for image in extraction.images {
                try Task.checkCancellation()
                result.append(try prepare(imageData: image.jpeg, name: "\(base) — page \(image.page).jpg"))
            }
            try Task.checkCancellation()
        } catch { discard(result); throw error }
        return (result, extraction)
    }

    /// Deletes the files of attachments that were never sent (removed chips, cancelled reads).
    func discard(_ attachments: [ChatAttachment]) {
        for attachment in attachments { if let url = fileURL(for: attachment) { try? FileManager.default.removeItem(at: url) } }
    }

    func prepare(imageData: Data, name: String) throws -> ChatAttachment {
        let encoded = try Self.encodeImageResult(imageData, name: name)
        return try store(encoded.data, kind: .image, mime: encoded.mime, name: encoded.name, ext: String(encoded.mime.split(separator: "/").last ?? "img"))
    }

    private func prepareBinaryMedia(fileURL: URL, fileSize: Int?, mime: String, name: String) throws -> ChatAttachment {
        let limit = HerdrClient.TaskFile.maxBytes
        guard let size = fileSize, size <= limit else { throw AttachmentError.tooLarge(name, "8 MB") }
        let handle = try FileHandle(forReadingFrom: fileURL)
        defer { try? handle.close() }
        let data = try handle.read(upToCount: limit + 1) ?? Data()
        guard !data.isEmpty else { throw AttachmentError.unreadable(name) }
        guard data.count <= limit else { throw AttachmentError.tooLarge(name, "8 MB") }
        return try store(data, kind: .video, mime: mime, name: name, ext: fileURL.pathExtension.lowercased())
    }

    private func store(_ data: Data, kind: ChatAttachment.Kind, mime: String, name: String, ext: String) throws -> ChatAttachment {
        let id = UUID()
        let fileName = "\(id.uuidString.lowercased()).\(ext)"
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try data.write(to: directory.appending(path: fileName), options: .atomic)
        return ChatAttachment(id: id, kind: kind, name: name, mimeType: mime, byteCount: data.count, fileName: fileName)
    }

    func fileURL(for attachment: ChatAttachment) -> URL? { attachment.fileName.map { directory.appending(path: $0) } }

    /// Draft chips own their files. Give a returned queue item separate copies from its transcript row.
    func copyForDraft(_ attachments: [ChatAttachment]) throws -> [ChatAttachment] {
        var copies: [ChatAttachment] = []
        do {
            for attachment in attachments {
                guard let url = fileURL(for: attachment) else {
                    copies.append(attachment)
                    continue
                }
                var copy = try store(Data(contentsOf: url), kind: attachment.kind, mime: attachment.mimeType,
                                     name: attachment.name, ext: url.pathExtension)
                copy.text = attachment.text
                copy.pageCount = attachment.pageCount
                copy.summary = attachment.summary
                copy.sourceArtifactID = attachment.sourceArtifactID
                copies.append(copy)
            }
            return copies
        } catch {
            discard(copies)
            throw error
        }
    }

    func retryPayload(_ attachments: [ChatAttachment], workspace: Bool) throws -> (images: [String], files: [HerdrClient.TaskFile]) {
        if workspace {
            let files = try attachments.map(taskFile(for:))
            try HerdrClient.TaskFile.validate(files)
            return ([], files)
        }
        if let movie = attachments.first(where: { $0.kind == .video }) {
            throw BackendError.unavailable("Sending “\(movie.name)” requires a workspace bot.")
        }
        return (try attachments.filter { $0.kind == .image }.map(dataURL(for:)), [])
    }

    func taskFile(for attachment: ChatAttachment) throws -> HerdrClient.TaskFile {
        if let text = attachment.text { return .init(name: attachment.name, mime: "text/plain", data: Data(text.utf8)) }
        guard let url = fileURL(for: attachment), let data = try? Data(contentsOf: url) else { throw AttachmentError.unreadable(attachment.name) }
        return .init(name: attachment.name, mime: attachment.mimeType, data: data)
    }

    func dataURL(for attachment: ChatAttachment) throws -> String {
        guard attachment.kind == .image, let url = fileURL(for: attachment), let data = try? Data(contentsOf: url) else { throw AttachmentError.unreadable(attachment.name) }
        return Self.dataURL(mime: attachment.mimeType, data: data)
    }

    static func dataURL(mime: String, data: Data) -> String { "data:\(mime);base64,\(data.base64EncodedString())" }
    static func dataURLLength(mime: String, byteCount: Int) -> Int { "data:\(mime);base64,".utf8.count + (byteCount + 2) / 3 * 4 }

    static func textContent(_ data: Data, name: String) throws -> String {
        guard data.count <= maxTextBytes else { throw AttachmentError.tooLarge(name, "200 KB") }
        guard !data.contains(0), let text = String(data: data, encoding: .utf8) else { throw AttachmentError.unsupported(name) }
        return text
    }

    /// Passes a supported image through when it already fits; otherwise transcodes or re-encodes it
    /// (PNG when it has alpha, else JPEG at falling quality) with EXIF orientation baked in, shrinking the
    /// long edge until the data URL fits `maxBytes`.
    static func encodeImage(_ data: Data, name: String = "image", maxEdge: Int = maxImageEdge, maxBytes: Int = maxImageDataURLBytes) throws -> (data: Data, mime: String) {
        let result = try encodeImageResult(data, name: name, maxEdge: maxEdge, maxBytes: maxBytes)
        return (result.data, result.mime)
    }

    static func encodeImageResult(_ data: Data, name: String = "image", maxEdge: Int = maxImageEdge, maxBytes: Int = maxImageDataURLBytes) throws -> (data: Data, mime: String, name: String) {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let type = CGImageSourceGetType(source) as String?,
              imageTypes[type] != nil || UTType(type)?.conforms(to: .image) == true else {
            throw AttachmentError.unsupported(name)
        }
        let count = CGImageSourceGetCount(source)
        guard count > 0 else { throw AttachmentError.unreadable(name) }
        let rawIndex = CGImageSourceGetPrimaryImageIndex(source)
        let index = (0..<count).contains(rawIndex) ? rawIndex : 0
        let properties = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any] ?? [:]
        let width = properties[kCGImagePropertyPixelWidth] as? Int ?? 0, height = properties[kCGImagePropertyPixelHeight] as? Int ?? 0
        guard width > 0, height > 0 else { throw AttachmentError.unreadable(name) }
        let longEdge = max(width, height)
        if let mime = imageTypes[type], longEdge <= maxEdge, dataURLLength(mime: mime, byteCount: data.count) <= maxBytes {
            return (data, mime, name)
        }
        let hasAlpha = properties[kCGImagePropertyHasAlpha] as? Bool ?? false
        var edge = min(longEdge, maxEdge)
        while true {
            let options: [CFString: Any] = [kCGImageSourceCreateThumbnailFromImageAlways: true, kCGImageSourceCreateThumbnailWithTransform: true, kCGImageSourceThumbnailMaxPixelSize: edge]
            guard let image = CGImageSourceCreateThumbnailAtIndex(source, index, options as CFDictionary) else { throw AttachmentError.unreadable(name) }
            let attempts: [(UTType, Double?)] = hasAlpha ? [(.png, nil)] : [(.jpeg, 0.85), (.jpeg, 0.7), (.jpeg, 0.5)]
            for (format, quality) in attempts {
                if let encoded = encode(image, as: format, quality: quality),
                   let mime = format.preferredMIMEType,
                   dataURLLength(mime: mime, byteCount: encoded.count) <= maxBytes {
                    return (encoded, mime, normalizedImageName(name, sourceType: type, targetMime: mime))
                }
            }
            let nextEdge = edge * 3 / 4
            guard nextEdge >= 256 else { break }
            edge = nextEdge
        }
        throw AttachmentError.tooLarge(name, "5 MB after encoding")
    }

    static func normalizedImageName(_ name: String, sourceType: String, targetMime: String) -> String {
        if imageTypes[sourceType] == targetMime { return name }
        let targetExt = targetMime == "image/png" ? "png" : "jpg"
        let base = (name as NSString).pathExtension.isEmpty ? name : (name as NSString).deletingPathExtension
        return "\(base).\(targetExt)"
    }

    static func encode(_ image: CGImage, as type: UTType, quality: Double?) -> Data? {
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else { return nil }
        let options: [CFString: Any] = quality.map { [kCGImageDestinationLossyCompressionQuality: $0] } ?? [:]
        CGImageDestinationAddImage(destination, image, options as CFDictionary)
        return CGImageDestinationFinalize(destination) ? output as Data : nil
    }

    /// `File: name` followed by the text in a fence longer than any backtick run inside it.
    static func fencedBlock(name: String, text: String) -> String {
        var longest = 0, run = 0
        for character in text { run = character == "`" ? run + 1 : 0; longest = max(longest, run) }
        let fence = String(repeating: "`", count: max(3, longest + 1))
        return "File: \(name)\n\(fence)\n\(text.hasSuffix("\n") ? String(text.dropLast()) : text)\n\(fence)"
    }

    static func compose(text: String, attachments: [ChatAttachment]) -> String {
        let files = attachments.compactMap { attachment in attachment.text.map { fencedBlock(name: attachment.name, text: $0) } }
        guard !files.isEmpty else { return text }
        return ([text].filter { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty } + files).joined(separator: "\n\n")
    }
}
