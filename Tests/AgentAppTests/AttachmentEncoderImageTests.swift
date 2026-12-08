import AppKit
import CoreGraphics
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers
@testable import AgentApp

struct AttachmentEncoderImageTests {
    private static func workspace() -> (folder: URL, encoder: AttachmentEncoder) {
        let folder = FileManager.default.temporaryDirectory.appending(path: "agentapp-heic-\(UUID().uuidString)", directoryHint: .isDirectory)
        return (folder, AttachmentEncoder(directory: folder.appending(path: "attachments", directoryHint: .isDirectory)))
    }

    private static func makeImage(width: Int, height: Int, alpha: Bool) throws -> CGImage {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo: UInt32 = alpha
            ? CGImageAlphaInfo.premultipliedLast.rawValue
            : CGImageAlphaInfo.noneSkipLast.rawValue
        let context = try #require(CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ))
        if alpha {
            context.clear(CGRect(x: 0, y: 0, width: width, height: height))
            context.setFillColor(CGColor(red: 0.2, green: 0.6, blue: 0.9, alpha: 0.5))
            context.fill(CGRect(x: 0, y: 0, width: width / 2, height: height))
        } else {
            context.setFillColor(CGColor(red: 0.9, green: 0.2, blue: 0.1, alpha: 1))
            context.fill(CGRect(x: 0, y: 0, width: width, height: height / 2))
            context.setFillColor(CGColor(red: 0.1, green: 0.3, blue: 0.9, alpha: 1))
            context.fill(CGRect(x: 0, y: height / 2, width: width, height: height - height / 2))
        }
        return try #require(context.makeImage())
    }

    private static func encode(_ image: CGImage, as type: UTType, orientation: Int? = nil) throws -> Data {
        let output = NSMutableData()
        let destination = try #require(CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil))
        var properties: [CFString: Any] = [:]
        if let orientation {
            properties[kCGImagePropertyOrientation] = orientation
        }
        CGImageDestinationAddImage(destination, image, properties as CFDictionary)
        #expect(CGImageDestinationFinalize(destination))
        return output as Data
    }

    private static func imageMetadata(_ data: Data) throws -> (type: String, width: Int, height: Int, orientation: Int?, hasAlpha: Bool) {
        let source = try #require(CGImageSourceCreateWithData(data as CFData, nil))
        let type = try #require(CGImageSourceGetType(source) as String?)
        let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any] ?? [:]
        let width = props[kCGImagePropertyPixelWidth] as? Int ?? 0
        let height = props[kCGImagePropertyPixelHeight] as? Int ?? 0
        let orientation = props[kCGImagePropertyOrientation] as? Int
        let hasAlpha = props[kCGImagePropertyHasAlpha] as? Bool ?? false
        return (type, width, height, orientation, hasAlpha)
    }

    @Test func heicOpaqueTranscodesToJpegAndNormalizesFilename() async throws {
        let (folder, encoder) = Self.workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        let heic = try Self.encode(try Self.makeImage(width: 120, height: 80, alpha: false), as: .heic)
        let url = folder.appending(path: "IMG_0351.HEIC")
        try heic.write(to: url)

        let prepared = try encoder.prepare(fileURL: url)
        #expect(prepared.kind == .image)
        #expect(prepared.name == "IMG_0351.jpg")
        #expect(prepared.mimeType == "image/jpeg")

        let dataURL = try encoder.dataURL(for: prepared)
        #expect(dataURL.hasPrefix("data:image/jpeg;base64,"))

        let taskFile = try encoder.taskFile(for: prepared)
        #expect(taskFile.name == "IMG_0351.jpg")
        #expect(taskFile.mime == "image/jpeg")

        let meta = try Self.imageMetadata(taskFile.data)
        #expect(meta.type == UTType.jpeg.identifier)
        #expect(meta.width == 120 && meta.height == 80)

        let (detailed, extraction) = try await encoder.prepareAllDetailed(fileURL: url)
        #expect(extraction == nil)
        #expect(detailed.count == 1)
        #expect(detailed[0].name == "IMG_0351.jpg")
        #expect(detailed[0].mimeType == "image/jpeg")
    }

    @Test func heicWithExifOrientationBakesTransformIntoOutput() throws {
        let (folder, encoder) = Self.workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        // Raw pixels 120x60 with EXIF orientation 6 (90 deg CW) -> displayed portrait 60x120.
        let heic = try Self.encode(try Self.makeImage(width: 120, height: 60, alpha: false), as: .heic, orientation: 6)
        let url = folder.appending(path: "rotated.heic")
        try heic.write(to: url)

        let attachment = try encoder.prepare(fileURL: url)
        #expect(attachment.name == "rotated.jpg")
        #expect(attachment.mimeType == "image/jpeg")

        let taskFile = try encoder.taskFile(for: attachment)
        let meta = try Self.imageMetadata(taskFile.data)
        #expect(meta.type == UTType.jpeg.identifier)
        #expect(meta.width == 60 && meta.height == 120)
        #expect(meta.orientation == nil || meta.orientation == 1)
    }

    @Test func alphaBearingHeicAndTiffTranscodeToPng() throws {
        let (folder, encoder) = Self.workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        let alphaImage = try Self.makeImage(width: 64, height: 64, alpha: true)

        let heicData = try Self.encode(alphaImage, as: .heic)
        let heicURL = folder.appending(path: "sticker.HEIC")
        try heicData.write(to: heicURL)
        let heicAttachment = try encoder.prepare(fileURL: heicURL)
        #expect(heicAttachment.name == "sticker.png")
        #expect(heicAttachment.mimeType == "image/png")
        let heicOut = try Self.imageMetadata(try encoder.taskFile(for: heicAttachment).data)
        #expect(heicOut.type == UTType.png.identifier)
        #expect(heicOut.hasAlpha)

        let tiffData = try Self.encode(alphaImage, as: .tiff)
        let tiffURL = folder.appending(path: "layer.tiff")
        try tiffData.write(to: tiffURL)
        let tiffAttachment = try encoder.prepare(fileURL: tiffURL)
        #expect(tiffAttachment.name == "layer.png")
        #expect(tiffAttachment.mimeType == "image/png")
        let tiffOut = try Self.imageMetadata(try encoder.taskFile(for: tiffAttachment).data)
        #expect(tiffOut.type == UTType.png.identifier)
        #expect(tiffOut.hasAlpha)
    }

    @Test func opaqueBmpAndOversizedHeicRespectMaxEdge() throws {
        let (folder, encoder) = Self.workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        let bmpData = try Self.encode(try Self.makeImage(width: 64, height: 48, alpha: false), as: .bmp)
        let bmpURL = folder.appending(path: "icon.bmp")
        try bmpData.write(to: bmpURL)
        let bmpAttachment = try encoder.prepare(fileURL: bmpURL)
        #expect(bmpAttachment.name == "icon.jpg")
        #expect(bmpAttachment.mimeType == "image/jpeg")

        let largeHeic = try Self.encode(try Self.makeImage(width: 600, height: 300, alpha: false), as: .heic)
        let resized = try AttachmentEncoder.encodeImageResult(largeHeic, name: "wide.HEIC", maxEdge: 256, maxBytes: AttachmentEncoder.maxImageDataURLBytes)
        #expect(resized.mime == "image/jpeg")
        #expect(resized.name == "wide.jpg")
        let meta = try Self.imageMetadata(resized.data)
        #expect(max(meta.width, meta.height) <= 256)
    }

    @Test func passthroughFormatsRemainUntouched() throws {
        let (folder, encoder) = Self.workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        let image = try Self.makeImage(width: 32, height: 24, alpha: false)
        let pngData = try Self.encode(image, as: .png)
        let jpegData = try Self.encode(image, as: .jpeg)
        let gifData = try Self.encode(image, as: .gif)
        // Minimal valid 1x1 WebP (VP8 lossless) header/payload recognized by ImageIO.
        let webpData = Data([
            0x52, 0x49, 0x46, 0x46, 0x1A, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50,
            0x56, 0x50, 0x38, 0x4C, 0x0D, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00,
            0x00, 0x88, 0x88, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
        ])

        let cases: [(name: String, data: Data, mime: String)] = [
            ("shot.PNG", pngData, "image/png"),
            ("photo.JPG", jpegData, "image/jpeg"),
            ("anim.gif", gifData, "image/gif"),
            ("pic.webp", webpData, "image/webp")
        ]
        for item in cases {
            let url = folder.appending(path: item.name)
            try item.data.write(to: url)
            let attachment = try encoder.prepare(fileURL: url)
            #expect(attachment.name == item.name)
            #expect(attachment.mimeType == item.mime)
            let stored = try encoder.taskFile(for: attachment).data
            #expect(stored == item.data)
        }
    }

    @Test func unreadableUnsupportedAndOversizedErrorsArePreserved() throws {
        #expect(throws: AttachmentError.unsupported("blob.bin")) {
            try AttachmentEncoder.encodeImage(Data([0, 1, 2, 3, 4, 5]), name: "blob.bin")
        }

        let heic = try Self.encode(try Self.makeImage(width: 400, height: 400, alpha: false), as: .heic)
        #expect(throws: AttachmentError.tooLarge("huge.heic", "5 MB after encoding")) {
            try AttachmentEncoder.encodeImage(heic, name: "huge.heic", maxEdge: 512, maxBytes: 10)
        }

        // Truncated/corrupt HEIC header without valid dimensions.
        let corrupt = Data(heic.prefix(24))
        do {
            _ = try AttachmentEncoder.encodeImage(corrupt, name: "bad.heic")
            Issue.record("Expected corrupt HEIC to throw")
        } catch let error as AttachmentError {
            #expect(error == .unreadable("bad.heic") || error == .unsupported("bad.heic"))
        }
    }

    @Test @MainActor func heicConformsToImagePickerAndPasteboard() throws {
        #expect(UTType.heic.conforms(to: .image))
        #expect(UTType.heif.conforms(to: .image))

        let heic = try Self.encode(try Self.makeImage(width: 24, height: 24, alpha: false), as: .heic)
        let item = NSPasteboardItem()
        item.setData(heic, forType: NSPasteboard.PasteboardType(UTType.heic.identifier))
        guard case .images(let images) = PasteboardAttachments.item(files: [], items: [item]) else {
            Issue.record("Expected pasted HEIC image")
            return
        }
        #expect(images.count == 1)
        #expect(images[0].name == "Pasted image.heic")
        #expect(images[0].data == heic)
    }

    @Test func heicUsesPrimaryImageIndexWhenNonZero() throws {
        let output = NSMutableData()
        let destination = try #require(CGImageDestinationCreateWithData(output, UTType.heic.identifier as CFString, 2, nil))
        let auxiliary = try Self.makeImage(width: 160, height: 160, alpha: false)
        let primary = try Self.makeImage(width: 120, height: 80, alpha: false)
        CGImageDestinationAddImage(destination, auxiliary, [kCGImagePropertyPrimaryImage: false] as CFDictionary)
        CGImageDestinationAddImage(destination, primary, [kCGImagePropertyPrimaryImage: true] as CFDictionary)
        #expect(CGImageDestinationFinalize(destination))

        let data = output as Data
        let source = try #require(CGImageSourceCreateWithData(data as CFData, nil))
        #expect(CGImageSourceGetCount(source) == 2)
        #expect(CGImageSourceGetPrimaryImageIndex(source) == 1)

        let result = try AttachmentEncoder.encodeImageResult(data, name: "multi.heic")
        #expect(result.name == "multi.jpg")
        #expect(result.mime == "image/jpeg")
        let meta = try Self.imageMetadata(result.data)
        #expect(meta.width == 120 && meta.height == 80)
    }
}
