import AppKit
import Foundation
import Testing
@testable import AgentApp

// Embedded images are cached under a short hash of their data (performance audit 2026-12-04, #16). http images stay
// with AsyncImage, which loads them again each time they appear.

@Suite struct RemoteImageCacheTests {
    private func png() throws -> Data {
        let bitmap = try #require(NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 120, pixelsHigh: 60,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        return try #require(bitmap.representation(using: .png, properties: [:]))
    }

    @Test func embeddedImagesAreKeyedByAHash() throws {
        let value = "data:image/png;base64," + (try png()).base64EncodedString()
        let key = PreparedImageCache.key(for: .embedded(value), pixels: 40)
        #expect(key.count < 120 && key.hasPrefix("data/40/"))
        #expect(PreparedImageCache.key(for: .embedded(value), pixels: 40) == key)
        #expect(PreparedImageCache.key(for: .embedded(value + "AA"), pixels: 40) != key)
        #expect(PreparedImageCache.key(for: .embedded(value), pixels: 80) != key)
    }
}
