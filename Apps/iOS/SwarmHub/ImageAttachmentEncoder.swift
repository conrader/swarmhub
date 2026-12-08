import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// An encoded file attachment ready to upload to HerdrWorkspace's `/with-files` endpoints.
struct TaskAttachment: Codable, Equatable, Sendable, Identifiable {
    static let maxCount = 4
    static let maxTotalBytes = 8 * 1024 * 1024
    static let maxImageEdge = 2048
    static let maxSingleImageBytes = 5 * 1024 * 1024
    static let emptyTextFallback = "Read the attached files."

    let id: UUID
    let name: String
    let mime: String
    let data: Data

    init(id: UUID = UUID(), name: String, mime: String, data: Data) {
        self.id = id
        self.name = name
        self.mime = mime
        self.data = data
    }

    var uploadName: String {
        let cleaned = String(name.unicodeScalars.map { scalar in
            (scalar.isASCII && (CharacterSet.alphanumerics.contains(scalar) || " ._-".unicodeScalars.contains(scalar)))
                ? Character(String(scalar))
                : "_"
        }.prefix(170)).trimmingCharacters(in: .whitespacesAndNewlines)
        return cleaned.isEmpty || cleaned == "." || cleaned == ".." ? "attachment" : cleaned
    }

    static func validate(_ files: [TaskAttachment]) throws {
        guard files.count <= maxCount else {
            throw ImageAttachmentError.tooMany(maxCount)
        }
        let total = files.reduce(0) { $0 + $1.data.count }
        guard total <= maxTotalBytes else {
            throw ImageAttachmentError.totalTooLarge
        }
    }
}

enum ImageAttachmentError: LocalizedError, Equatable {
    case unsupported(String)
    case unreadable(String)
    case tooLarge(String)
    case tooMany(Int)
    case totalTooLarge

    var errorDescription: String? {
        switch self {
        case .unsupported(let name): "Can’t attach “\(name)”: unsupported image format."
        case .unreadable(let name): "Can’t read “\(name)”."
        case .tooLarge(let name): "Can’t attach “\(name)”: image is too large after resizing."
        case .tooMany(let limit): "Attach up to \(limit) photos per message."
        case .totalTooLarge: "Attached photos must total 8 MB or less."
        }
    }
}

/// Encodes iOS photos (including HEIC/HEIF, PNG, JPEG, GIF, WebP, TIFF) for HerdrWorkspace.
/// Non-passthrough formats (e.g. HEIC/HEIF), rotated images (EXIF orientation != 1), and
/// oversized images are transcoded with `kCGImageSourceCreateThumbnailWithTransform: true`
/// to JPEG (no alpha) or PNG (with alpha), long edge <= 2048 px, within size limits.
enum ImageAttachmentEncoder {
    static let passthroughTypes: [String: String] = [
        "public.png": "image/png",
        "public.jpeg": "image/jpeg",
        "com.compuserve.gif": "image/gif",
        "org.webmproject.webp": "image/webp",
    ]

    static func encode(
        _ data: Data,
        name: String = "photo.jpg",
        maxEdge: Int = TaskAttachment.maxImageEdge,
        maxBytes: Int = TaskAttachment.maxSingleImageBytes
    ) throws -> TaskAttachment {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let sourceType = CGImageSourceGetType(source) as String? else {
            throw ImageAttachmentError.unsupported(name)
        }
        let primaryIndex = CGImageSourceGetPrimaryImageIndex(source)
        let properties = CGImageSourceCopyPropertiesAtIndex(source, primaryIndex, nil) as? [CFString: Any] ?? [:]
        let width = properties[kCGImagePropertyPixelWidth] as? Int ?? 0
        let height = properties[kCGImagePropertyPixelHeight] as? Int ?? 0
        guard width > 0, height > 0 else {
            throw ImageAttachmentError.unreadable(name)
        }

        let orientation = properties[kCGImagePropertyOrientation] as? Int ?? 1
        let longEdge = max(width, height)

        if let passthroughMime = passthroughTypes[sourceType],
           longEdge <= maxEdge,
           data.count <= maxBytes,
           orientation == 1 {
            return TaskAttachment(
                name: normalizedName(name, forMime: passthroughMime),
                mime: passthroughMime,
                data: data
            )
        }

        let hasAlpha = properties[kCGImagePropertyHasAlpha] as? Bool ?? false
        var edge = min(longEdge, maxEdge)
        while true {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: edge,
            ]
            guard let image = CGImageSourceCreateThumbnailAtIndex(source, primaryIndex, options as CFDictionary) else {
                throw ImageAttachmentError.unreadable(name)
            }
            let imageHasAlpha = hasAlpha && image.hasAlphaChannel
            let attempts: [(UTType, Double?)] = imageHasAlpha
                ? [(.png, nil)]
                : [(.jpeg, 0.85), (.jpeg, 0.7), (.jpeg, 0.5)]
            for (format, quality) in attempts {
                if let encoded = encodeCGImage(image, as: format, quality: quality),
                   encoded.count <= maxBytes,
                   let mime = format.preferredMIMEType {
                    return TaskAttachment(
                        name: normalizedName(name, forMime: mime),
                        mime: mime,
                        data: encoded
                    )
                }
            }
            if edge <= 256 { break }
            edge = max(256, edge * 3 / 4)
        }

        throw ImageAttachmentError.tooLarge(name)
    }

    static func encodeCGImage(_ image: CGImage, as type: UTType, quality: Double?) -> Data? {
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else {
            return nil
        }
        let options: [CFString: Any] = quality.map { [kCGImageDestinationLossyCompressionQuality: $0] } ?? [:]
        CGImageDestinationAddImage(destination, image, options as CFDictionary)
        return CGImageDestinationFinalize(destination) ? output as Data : nil
    }

    static func normalizedName(_ name: String, forMime mime: String) -> String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let baseName = trimmed.isEmpty ? "photo" : trimmed
        let nsName = baseName as NSString
        let ext = nsName.pathExtension.lowercased()
        let stem = ext.isEmpty ? baseName : nsName.deletingPathExtension

        let targetExt: String
        let acceptedExts: Set<String>
        switch mime {
        case "image/jpeg":
            targetExt = "jpg"
            acceptedExts = ["jpg", "jpeg"]
        case "image/png":
            targetExt = "png"
            acceptedExts = ["png"]
        case "image/gif":
            targetExt = "gif"
            acceptedExts = ["gif"]
        case "image/webp":
            targetExt = "webp"
            acceptedExts = ["webp"]
        default:
            return baseName
        }

        if acceptedExts.contains(ext) {
            return baseName
        }
        let safeStem = stem.isEmpty ? "photo" : stem
        return "\(safeStem).\(targetExt)"
    }
}

private extension CGImage {
    var hasAlphaChannel: Bool {
        switch alphaInfo {
        case .first, .last, .premultipliedFirst, .premultipliedLast, .alphaOnly:
            return true
        case .none, .noneSkipFirst, .noneSkipLast:
            return false
        @unknown default:
            return false
        }
    }
}
