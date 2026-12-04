import AppKit
import Foundation
import Testing
@testable import AgentApp

// Embedded images are cached under a short hash of their data, and http images go through the same cache
// (performance audit 2026-12-04, #16).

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

    @Test func httpImagesAreFetchedOnceAndScaled() async throws {
        let data = try png()
        let (host, session) = MockHTTPProtocol.serve { _ in (200, data) }
        let cache = PreparedImageCache(session: session)
        let url = try #require(URL(string: "http://\(host)/picture.png"))
        let thumb = try #require(await cache.image(.remote(url), pixels: 40))
        #expect(thumb.width == 40 && thumb.height == 20)
        #expect(await cache.image(.remote(url), pixels: 40) === thumb)
        #expect(MockHTTPProtocol.recorded(host).count == 1)
        #expect(await cache.image(.remote(url), pixels: 0)?.width == 120)
        let (broken, brokenSession) = MockHTTPProtocol.serve { _ in (404, Data()) }
        #expect(await PreparedImageCache(session: brokenSession).image(.remote(try #require(URL(string: "http://\(broken)/x.png"))), pixels: 40) == nil)
    }
}
