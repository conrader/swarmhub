#!/usr/bin/env swift
// Renders a crisp 2x Retina (1200x760 px @ 144 DPI = 600x380 pt) dark-studio DMG background
// matching SwarmHub's native macOS & swarmhub.org aesthetic.
// Usage: xcrun swift scripts/render-dmg-background.swift /path/to/background.png

import AppKit
import CoreGraphics
import Foundation

guard CommandLine.arguments.count == 2 else {
    fputs("Usage: \(CommandLine.arguments[0]) OUTPUT_PNG\n", stderr)
    exit(64)
}

let outputURL = URL(fileURLWithPath: CommandLine.arguments[1])
let ptWidth: CGFloat = 600
let ptHeight: CGFloat = 380
let scale: CGFloat = 2
let pxWidth = Int(ptWidth * scale)
let pxHeight = Int(ptHeight * scale)

guard let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil,
    pixelsWide: pxWidth,
    pixelsHigh: pxHeight,
    bitsPerSample: 8,
    samplesPerPixel: 4,
    hasAlpha: true,
    isPlanar: false,
    colorSpaceName: .deviceRGB,
    bytesPerRow: 0,
    bitsPerPixel: 0
) else {
    fputs("Failed to allocate bitmap.\n", stderr)
    exit(1)
}
rep.size = NSSize(width: ptWidth, height: ptHeight)

NSGraphicsContext.saveGraphicsState()
guard let nsCtx = NSGraphicsContext(bitmapImageRep: rep) else {
    fputs("Failed to create graphics context.\n", stderr)
    exit(1)
}
NSGraphicsContext.current = nsCtx
let cg = nsCtx.cgContext
cg.setAllowsAntialiasing(true)
cg.setShouldAntialias(true)

// 1. Deep studio dark vertical gradient (#0D0F14 -> #090A0D)
let cs = CGColorSpaceCreateDeviceRGB()
let bgColors = [
    CGColor(red: 0.082, green: 0.094, blue: 0.125, alpha: 1.0),
    CGColor(red: 0.043, green: 0.047, blue: 0.063, alpha: 1.0),
] as CFArray
if let grad = CGGradient(colorsSpace: cs, colors: bgColors, locations: [0.0, 1.0]) {
    cg.drawLinearGradient(
        grad,
        start: CGPoint(x: ptWidth / 2, y: ptHeight),
        end: CGPoint(x: ptWidth / 2, y: 0),
        options: []
    )
}

// 2. Subtle radial spotlight behind the icon row
let glowColors = [
    CGColor(red: 0.28, green: 0.48, blue: 0.98, alpha: 0.11),
    CGColor(red: 0.28, green: 0.48, blue: 0.98, alpha: 0.0),
] as CFArray
if let glow = CGGradient(colorsSpace: cs, colors: glowColors, locations: [0.0, 1.0]) {
    cg.drawRadialGradient(
        glow,
        startCenter: CGPoint(x: ptWidth / 2, y: ptHeight * 0.54),
        startRadius: 0,
        endCenter: CGPoint(x: ptWidth / 2, y: ptHeight * 0.54),
        endRadius: 270,
        options: []
    )
}

// 3. Subtle rounded-square drop target halo behind Applications (right side: x=435, y=195 in top-down -> 185 in bottom-up)
let centerY: CGFloat = ptHeight - 178
let cardSize: CGFloat = 148
for cx in [CGFloat(165), CGFloat(435)] {
    let rect = CGRect(x: cx - cardSize / 2, y: centerY - cardSize / 2, width: cardSize, height: cardSize)
    let path = CGPath(roundedRect: rect, cornerWidth: 28, cornerHeight: 28, transform: nil)
    cg.addPath(path)
    cg.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: cx == 435 ? 0.035 : 0.025))
    cg.fillPath()

    cg.addPath(path)
    if cx == 435 {
        cg.setLineDash(phase: 0, lengths: [6, 5])
        cg.setStrokeColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.18))
    } else {
        cg.setLineDash(phase: 0, lengths: [])
        cg.setStrokeColor(CGColor(red: 1, green: 1, blue: 1, alpha: 0.10))
    }
    cg.setLineWidth(1.25)
    cg.strokePath()
}
cg.setLineDash(phase: 0, lengths: [])

// 4. Clean centered chevron arrow pointing from SwarmHub.app -> Applications
let arrowStartX: CGFloat = 266
let arrowEndX: CGFloat = 334
let headSize: CGFloat = 10
cg.setStrokeColor(CGColor(red: 0.84, green: 0.88, blue: 0.96, alpha: 0.65))
cg.setLineWidth(2.4)
cg.setLineCap(.round)
cg.setLineJoin(.round)
cg.beginPath()
cg.move(to: CGPoint(x: arrowStartX, y: centerY))
cg.addLine(to: CGPoint(x: arrowEndX, y: centerY))
cg.move(to: CGPoint(x: arrowEndX - headSize, y: centerY + headSize))
cg.addLine(to: CGPoint(x: arrowEndX, y: centerY))
cg.addLine(to: CGPoint(x: arrowEndX - headSize, y: centerY - headSize))
cg.strokePath()

// 5. Crisp subtle footer instruction
let caption = "Drag SwarmHub to Applications"
let paragraph = NSMutableParagraphStyle()
paragraph.alignment = .center
let attrs: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 13.5, weight: .medium),
    .foregroundColor: NSColor(calibratedWhite: 0.86, alpha: 0.72),
    .paragraphStyle: paragraph,
    .kern: 0.15,
]
let captionRect = CGRect(x: 0, y: 34, width: ptWidth, height: 24)
(caption as NSString).draw(in: captionRect, withAttributes: attrs)

// Subtle top wordmark
let title = "SwarmHub for Mac"
let titleAttrs: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 12.5, weight: .semibold),
    .foregroundColor: NSColor(calibratedWhite: 0.82, alpha: 0.45),
    .paragraphStyle: paragraph,
    .kern: 0.3,
]
(title as NSString).draw(in: CGRect(x: 0, y: ptHeight - 40, width: ptWidth, height: 22), withAttributes: titleAttrs)

NSGraphicsContext.restoreGraphicsState()

guard let png = rep.representation(using: .png, properties: [:]) else {
    fputs("Failed to encode PNG.\n", stderr)
    exit(1)
}
try png.write(to: outputURL, options: .atomic)
