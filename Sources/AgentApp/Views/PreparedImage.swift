import CryptoKit
import ImageIO
import SwiftUI

enum ImageSource: Hashable {
    case file(URL)
    case embedded(String)
}

actor PreparedImageCache {
    static let shared = PreparedImageCache()
    private let cache = NSCache<NSString, CGImage>()

    init() {
        cache.totalCostLimit = 32 * 1024 * 1024
        cache.countLimit = 128
    }

    /// An embedded image is keyed by a hash of its data, not by the whole base64 text.
    static func key(for input: ImageSource, pixels: Int) -> String {
        switch input {
        case .file(let url): "file/\(pixels)/\(url.path)"
        case .embedded(let value): "data/\(pixels)/" + SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
        }
    }

    /// A zero pixel limit requests the full-resolution preview.
    func image(_ input: ImageSource, pixels: Int) -> CGImage? {
        let key: NSString
        let source: CGImageSource?
        switch input {
        case .file(let url):
            guard let revision = try? url.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]) else { return nil }
            key = "file/\(pixels)/\(revision.contentModificationDate?.timeIntervalSince1970 ?? 0)/\(revision.fileSize ?? 0)/\(url.path)" as NSString
            if let hit = cache.object(forKey: key) { return hit }
            source = CGImageSourceCreateWithURL(url as CFURL, nil)
        case .embedded(let value):
            key = Self.key(for: input, pixels: pixels) as NSString
            if let hit = cache.object(forKey: key) { return hit }
            guard let comma = value.firstIndex(of: ","),
                  let bytes = Data(base64Encoded: String(value[value.index(after: comma)...])) else { return nil }
            source = CGImageSourceCreateWithData(bytes as CFData, nil)
        }
        guard let source else { return nil }
        return decode(source, key: key, pixels: pixels)
    }

    func image(data: Data, cacheKey: String, pixels: Int) -> CGImage? {
        let key = "bytes/\(pixels)/\(cacheKey)" as NSString
        if let hit = cache.object(forKey: key) { return hit }
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        return decode(source, key: key, pixels: pixels)
    }

    private func decode(_ source: CGImageSource, key: NSString, pixels: Int) -> CGImage? {
        var options: [CFString: Any] = [kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true, kCGImageSourceShouldCacheImmediately: true]
        if pixels > 0 { options[kCGImageSourceThumbnailMaxPixelSize] = pixels }
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else { return nil }
        cache.setObject(image, forKey: key, cost: image.bytesPerRow * image.height + key.length * 2)
        return image
    }
}

struct PreparedImage: View {
    let source: ImageSource
    let bounds: CGSize
    var fullResolution = false
    enum Sizing { case flexible, natural, fill }
    var sizing: Sizing = .flexible
    @Environment(\.displayScale) private var scale
    @State private var bitmap: CGImage?
    @State private var loadedRequest: Request?
    @State private var failed = false

    private struct Request: Equatable { let source: ImageSource; let pixels: Int }

    static func pixelLimit(bounds: CGSize, scale: CGFloat, fullResolution: Bool) -> Int {
        fullResolution ? 0 : max(1, Int(ceil(max(bounds.width, bounds.height) * scale)))
    }

    var body: some View {
        let request = Request(source: source, pixels: Self.pixelLimit(bounds: bounds, scale: scale, fullResolution: fullResolution))
        Group {
            if loadedRequest == request, let bitmap {
                let image = Image(decorative: bitmap, scale: scale).resizable()
                switch sizing {
                case .fill:
                    image.scaledToFill().frame(width: bounds.width, height: bounds.height).clipped()
                case .natural:
                    let width = CGFloat(bitmap.width) / scale
                    let height = CGFloat(bitmap.height) / scale
                    let factor = min(1, bounds.width / width, bounds.height / height)
                    image.scaledToFit().frame(maxWidth: width * factor, maxHeight: height * factor)
                case .flexible:
                    image.scaledToFit()
                        .frame(maxWidth: min(bounds.width, CGFloat(bitmap.width)), maxHeight: bounds.height)
                }
            } else if loadedRequest == request, failed {
                if bounds.height < 80 {
                    Image(systemName: "photo").foregroundStyle(.secondary).accessibilityLabel("Image preview unavailable")
                } else {
                    ChatMediaStatus(kind: .image, error: "Image preview unavailable")
                }
            } else {
                if bounds.height < 80 { ProgressView().controlSize(.small) }
                else { ChatMediaStatus(kind: .image) }
            }
        }
        .task(id: request) {
            guard loadedRequest != request || bitmap == nil else { return }
            failed = false
            let result = await PreparedImageCache.shared.image(source, pixels: request.pixels)
            guard !Task.isCancelled else { return }
            bitmap = result
            loadedRequest = request
            failed = result == nil
        }
    }
}
