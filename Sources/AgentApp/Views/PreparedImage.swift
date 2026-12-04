import CryptoKit
import ImageIO
import SwiftUI

enum ImageSource: Hashable {
    case file(URL)
    case embedded(String)
    /// An http(s) image; fetched with the cache's session, which keeps the response in its URL cache.
    case remote(URL)
}

actor PreparedImageCache {
    static let shared = PreparedImageCache()
    private let cache = NSCache<NSString, CGImage>()
    private let session: URLSession

    init(session: URLSession = .shared) {
        self.session = session
        cache.totalCostLimit = 32 * 1024 * 1024
        cache.countLimit = 128
    }

    /// An embedded image is keyed by a hash of its data, not by the whole base64 text.
    static func key(for input: ImageSource, pixels: Int) -> String {
        switch input {
        case .file(let url): "file/\(pixels)/\(url.path)"
        case .embedded(let value): "data/\(pixels)/" + SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
        case .remote(let url): "http/\(pixels)/\(url.absoluteString)"
        }
    }

    /// A zero pixel limit requests the full-resolution preview.
    func image(_ input: ImageSource, pixels: Int) async -> CGImage? {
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
        case .remote(let url):
            key = Self.key(for: input, pixels: pixels) as NSString
            if let hit = cache.object(forKey: key) { return hit }
            guard let (bytes, response) = try? await session.data(from: url),
                  (response as? HTTPURLResponse).map({ (200..<300).contains($0.statusCode) }) ?? true else { return nil }
            if let hit = cache.object(forKey: key) { return hit }
            source = CGImageSourceCreateWithData(bytes as CFData, nil)
        }
        guard let source else { return nil }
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
    @Environment(\.displayScale) private var scale
    @State private var bitmap: CGImage?
    @State private var failed = false

    private struct Request: Equatable { let source: ImageSource; let pixels: Int }

    var body: some View {
        let request = Request(source: source, pixels: fullResolution ? 0 : Int(ceil(max(bounds.width, bounds.height) * scale)))
        Group {
            if let bitmap {
                Image(decorative: bitmap, scale: scale).resizable().scaledToFit()
                    .frame(maxWidth: min(bounds.width, CGFloat(bitmap.width)), maxHeight: bounds.height)
            } else if failed {
                Label("Image preview unavailable", systemImage: "photo").font(.caption)
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .task(id: request) {
            bitmap = nil
            failed = false
            let result = await PreparedImageCache.shared.image(source, pixels: request.pixels)
            guard !Task.isCancelled else { return }
            bitmap = result
            failed = result == nil
        }
    }
}
