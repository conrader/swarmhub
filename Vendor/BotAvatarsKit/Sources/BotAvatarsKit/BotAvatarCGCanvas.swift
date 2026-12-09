import Foundation
import CoreGraphics
import SwiftUI

private let sRGBColorSpace = CGColorSpace(name: CGColorSpace.sRGB)!

struct AvatarGradientStop {
    let r: Double
    let g: Double
    let b: Double
    let a: Double
    let location: Double

    var swiftUIColor: Color {
        Color(.sRGB, red: r, green: g, blue: b, opacity: a)
    }

    var cgColor: CGColor {
        CGColor(colorSpace: sRGBColorSpace, components: [r, g, b, a])!
    }
}

enum AvatarShading {
    case color(r: Double, g: Double, b: Double, a: Double)
    case linearGradient(stops: [AvatarGradientStop], start: CGPoint, end: CGPoint)
    case radialGradient(stops: [AvatarGradientStop], center: CGPoint, startRadius: Double, endRadius: Double)
    case conicGradient(stops: [AvatarGradientStop], center: CGPoint, angleRadians: Double)
    case tiledImage(CGImage, origin: CGPoint, scale: Double)

    static func botColor(_ c: BotColor, alpha: Double = 1) -> AvatarShading {
        .color(r: c.r / 255, g: c.g / 255, b: c.b / 255, a: max(0, min(1, alpha)))
    }

    var swiftUIShading: GraphicsContext.Shading {
        switch self {
        case .color(let r, let g, let b, let a):
            return .color(Color(.sRGB, red: r, green: g, blue: b, opacity: a))
        case .linearGradient(let stops, let start, let end):
            return .linearGradient(
                Gradient(stops: stops.map { .init(color: $0.swiftUIColor, location: $0.location) }),
                startPoint: start,
                endPoint: end
            )
        case .radialGradient(let stops, let center, let startRadius, let endRadius):
            return .radialGradient(
                Gradient(stops: stops.map { .init(color: $0.swiftUIColor, location: $0.location) }),
                center: center,
                startRadius: startRadius,
                endRadius: endRadius
            )
        case .conicGradient(let stops, let center, let angleRadians):
            return .conicGradient(
                Gradient(stops: stops.map { .init(color: $0.swiftUIColor, location: $0.location) }),
                center: center,
                angle: .radians(angleRadians)
            )
        case .tiledImage(let cgImage, let origin, let scale):
            return .tiledImage(Image(decorative: cgImage, scale: 1).interpolation(.high), origin: origin, scale: scale)
        }
    }
}

protocol AvatarCanvas {
    var transform: CGAffineTransform { get set }
    var opacity: Double { get set }
    var isMultiplyBlend: Bool { get set }
    mutating func clip(to path: CGPath)
    mutating func fill(_ path: CGPath, with shading: AvatarShading)
    mutating func stroke(_ path: CGPath, with shading: AvatarShading, lineWidth: Double, lineCap: CGLineCap, lineJoin: CGLineJoin)
}

struct SwiftUICanvasAdapter: AvatarCanvas {
    var ctx: GraphicsContext

    var transform: CGAffineTransform {
        get { ctx.transform }
        set { ctx.transform = newValue }
    }

    var opacity: Double {
        get { ctx.opacity }
        set { ctx.opacity = newValue }
    }

    var isMultiplyBlend: Bool {
        get { ctx.blendMode == .multiply }
        set { ctx.blendMode = newValue ? .multiply : .normal }
    }

    mutating func clip(to path: CGPath) {
        ctx.clip(to: Path(path))
    }

    mutating func fill(_ path: CGPath, with shading: AvatarShading) {
        ctx.fill(Path(path), with: shading.swiftUIShading)
    }

    mutating func stroke(_ path: CGPath, with shading: AvatarShading, lineWidth: Double, lineCap: CGLineCap, lineJoin: CGLineJoin) {
        ctx.stroke(Path(path), with: shading.swiftUIShading, style: StrokeStyle(lineWidth: lineWidth, lineCap: lineCap, lineJoin: lineJoin))
    }
}

struct CGAvatarCanvas: AvatarCanvas {
    let cg: CGContext
    let baseCTM: CGAffineTransform
    var transform: CGAffineTransform = .identity
    var opacity: Double = 1
    var isMultiplyBlend: Bool = false
    private var clips: [(path: CGPath, transform: CGAffineTransform)] = []

    init(cg: CGContext) {
        self.cg = cg
        self.baseCTM = cg.ctm
        cg.setFillColorSpace(sRGBColorSpace)
        cg.setStrokeColorSpace(sRGBColorSpace)
    }

    @inline(__always) private func setFillRGBA(_ r: Double, _ g: Double, _ b: Double, _ a: Double) {
        var comps: (CGFloat, CGFloat, CGFloat, CGFloat) = (CGFloat(r), CGFloat(g), CGFloat(b), CGFloat(a))
        withUnsafePointer(to: &comps) { ptr in
            ptr.withMemoryRebound(to: CGFloat.self, capacity: 4) { cg.setFillColor($0) }
        }
    }

    @inline(__always) private func setStrokeRGBA(_ r: Double, _ g: Double, _ b: Double, _ a: Double) {
        var comps: (CGFloat, CGFloat, CGFloat, CGFloat) = (CGFloat(r), CGFloat(g), CGFloat(b), CGFloat(a))
        withUnsafePointer(to: &comps) { ptr in
            ptr.withMemoryRebound(to: CGFloat.self, capacity: 4) { cg.setStrokeColor($0) }
        }
    }

    mutating func clip(to path: CGPath) {
        clips.append((path, transform))
    }

    private func withPreparedContext(_ body: () -> Void) {
        cg.saveGState()
        defer { cg.restoreGState() }
        if clips.isEmpty {
            cg.concatenate(transform)
        } else {
            var applied = CGAffineTransform.identity
            for clip in clips {
                let delta = clip.transform.concatenating(applied.inverted())
                cg.concatenate(delta)
                applied = clip.transform
                cg.addPath(clip.path)
                cg.clip()
            }
            let delta = transform.concatenating(applied.inverted())
            cg.concatenate(delta)
        }
        cg.setAlpha(opacity)
        cg.setBlendMode(isMultiplyBlend ? .multiply : .normal)
        body()
    }

    private func makeCGGradient(_ stops: [AvatarGradientStop]) -> CGGradient? {
        let colors = stops.map(\.cgColor) as CFArray
        var locs = stops.map { CGFloat($0.location) }
        return CGGradient(colorsSpace: sRGBColorSpace, colors: colors, locations: &locs)
    }

    private func drawShadingClipped(_ shading: AvatarShading) {
        switch shading {
        case .color(let r, let g, let b, let a):
            setFillRGBA(r, g, b, a)
            cg.fillPath()
        case .linearGradient(let stops, let start, let end):
            guard let grad = makeCGGradient(stops) else { return }
            cg.clip()
            cg.drawLinearGradient(grad, start: start, end: end, options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
        case .radialGradient(let stops, let center, let startRadius, let endRadius):
            guard let grad = makeCGGradient(stops) else { return }
            cg.clip()
            cg.drawRadialGradient(grad, startCenter: center, startRadius: startRadius, endCenter: center, endRadius: endRadius, options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
        case .conicGradient(let stops, let center, let angleRadians):
            guard stops.count >= 2 else { return }
            cg.clip()
            let radius = 1000.0
            for i in 0..<(stops.count - 1) {
                let s0 = stops[i], s1 = stops[i + 1]
                let a0 = angleRadians + s0.location * 2 * .pi
                let a1 = angleRadians + s1.location * 2 * .pi
                guard a1 > a0 else { continue }
                let p = CGMutablePath()
                p.move(to: center)
                p.addLine(to: CGPoint(x: center.x + cos(a0) * radius, y: center.y + sin(a0) * radius))
                p.addLine(to: CGPoint(x: center.x + cos(a1) * radius, y: center.y + sin(a1) * radius))
                p.closeSubpath()
                let r = (s0.r + s1.r) * 0.5
                let g = (s0.g + s1.g) * 0.5
                let b = (s0.b + s1.b) * 0.5
                let a = (s0.a + s1.a) * 0.5
                setFillRGBA(r, g, b, a)
                cg.addPath(p)
                cg.fillPath()
            }
        case .tiledImage(let image, let origin, let scale):
            cg.clip()
            let rect = CGRect(x: origin.x, y: origin.y, width: Double(image.width) * scale, height: Double(image.height) * scale)
            cg.translateBy(x: 0, y: rect.minY + rect.maxY)
            cg.scaleBy(x: 1, y: -1)
            cg.interpolationQuality = .high
            cg.draw(image, in: rect)
        }
    }

    mutating func fill(_ path: CGPath, with shading: AvatarShading) {
        withPreparedContext {
            if case .color(let r, let g, let b, let a) = shading {
                setFillRGBA(r, g, b, a)
                cg.addPath(path)
                cg.fillPath()
            } else {
                cg.addPath(path)
                drawShadingClipped(shading)
            }
        }
    }

    mutating func stroke(_ path: CGPath, with shading: AvatarShading, lineWidth: Double, lineCap: CGLineCap, lineJoin: CGLineJoin) {
        withPreparedContext {
            cg.setLineWidth(lineWidth)
            cg.setLineCap(lineCap)
            cg.setLineJoin(lineJoin)
            if case .color(let r, let g, let b, let a) = shading {
                setStrokeRGBA(r, g, b, a)
                cg.addPath(path)
                cg.strokePath()
            } else {
                cg.addPath(path)
                cg.replacePathWithStrokedPath()
                drawShadingClipped(shading)
            }
        }
    }
}
