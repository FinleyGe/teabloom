#!/usr/bin/env swift
import AppKit
import CoreGraphics
import Foundation

// Renders a crisp macOS-style Teabloom app icon (1024x1024 + 512x512 PNG)
// and invokes `iconutil` to assemble `assets/AppIcon.icns`.

let fileManager = FileManager.default
let cwd = URL(fileURLWithPath: fileManager.currentDirectoryPath)
let assetsDir = cwd.appendingPathComponent("assets")
try fileManager.createDirectory(at: assetsDir, withIntermediateDirectories: true)

func renderIcon(size: Int) -> NSBitmapImageRep {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: size,
        pixelsHigh: size,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!
    rep.size = NSSize(width: size, height: size)

    NSGraphicsContext.saveGraphicsState()
    let ctx = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = ctx
    let cg = ctx.cgContext
    let s = CGFloat(size)

    // macOS icon inset (~10% padding for Dock proportions)
    let pad = s * 0.085
    let rect = CGRect(x: pad, y: pad, width: s - pad * 2, height: s - pad * 2)
    let radius = rect.width * 0.225

    // Subtle outer drop shadow
    cg.saveGState()
    cg.setShadow(
        offset: CGSize(width: 0, height: -s * 0.015),
        blur: s * 0.04,
        color: CGColor(red: 0.02, green: 0.14, blue: 0.10, alpha: 0.35)
    )
    let squircle = CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)
    cg.addPath(squircle)
    cg.setFillColor(CGColor(red: 0.05, green: 0.34, blue: 0.25, alpha: 1.0))
    cg.fillPath()
    cg.restoreGState()

    // Clip to squircle for interior artwork
    cg.saveGState()
    cg.addPath(squircle)
    cg.clip()

    // Deep botanical emerald-to-teal diagonal gradient
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    let bgColors = [
        CGColor(red: 0.08, green: 0.56, blue: 0.42, alpha: 1.0),
        CGColor(red: 0.04, green: 0.35, blue: 0.28, alpha: 1.0),
        CGColor(red: 0.02, green: 0.21, blue: 0.19, alpha: 1.0),
    ] as CFArray
    let bgGrad = CGGradient(colorsSpace: colorSpace, colors: bgColors, locations: [0.0, 0.55, 1.0])!
    cg.drawLinearGradient(
        bgGrad,
        start: CGPoint(x: rect.minX, y: rect.maxY),
        end: CGPoint(x: rect.maxX, y: rect.minY),
        options: []
    )

    // Soft radial bloom glow behind emblem
    let glowColors = [
        CGColor(red: 0.55, green: 0.96, blue: 0.78, alpha: 0.30),
        CGColor(red: 0.20, green: 0.75, blue: 0.58, alpha: 0.0),
    ] as CFArray
    let glowGrad = CGGradient(colorsSpace: colorSpace, colors: glowColors, locations: [0.0, 1.0])!
    let glowCenter = CGPoint(x: rect.midX, y: rect.midY + rect.height * 0.06)
    cg.drawRadialGradient(
        glowGrad,
        startCenter: glowCenter,
        startRadius: 0,
        endCenter: glowCenter,
        endRadius: rect.width * 0.48,
        options: []
    )

    // Subtle structured-grid accent lines (nod to TreeGrid workspace)
    cg.saveGState()
    cg.setStrokeColor(CGColor(red: 0.80, green: 0.98, blue: 0.90, alpha: 0.10))
    cg.setLineWidth(max(1.0, s * 0.004))
    let gridStep = rect.width / 5.0
    for i in 1..<5 {
        let x = rect.minX + gridStep * CGFloat(i)
        cg.move(to: CGPoint(x: x, y: rect.minY))
        cg.addLine(to: CGPoint(x: x, y: rect.maxY))
        let y = rect.minY + gridStep * CGFloat(i)
        cg.move(to: CGPoint(x: rect.minX, y: y))
        cg.addLine(to: CGPoint(x: rect.maxX, y: y))
    }
    cg.strokePath()
    cg.restoreGState()

    // Stylized blooming tea leaves (3 petals forming a clean Teabloom crest)
    let cx = rect.midX
    let cy = rect.midY - rect.height * 0.03
    let unit = rect.width

    func drawLeaf(
        origin: CGPoint,
        tip: CGPoint,
        ctrl1: CGPoint,
        ctrl2: CGPoint,
        startColor: CGColor,
        endColor: CGColor
    ) {
        let leaf = CGMutablePath()
        leaf.move(to: origin)
        leaf.addQuadCurve(to: tip, control: ctrl1)
        leaf.addQuadCurve(to: origin, control: ctrl2)
        leaf.closeSubpath()

        cg.saveGState()
        cg.setShadow(
            offset: CGSize(width: 0, height: -s * 0.008),
            blur: s * 0.025,
            color: CGColor(red: 0.0, green: 0.12, blue: 0.09, alpha: 0.35)
        )
        cg.addPath(leaf)
        cg.clip()
        let grad = CGGradient(colorsSpace: colorSpace, colors: [startColor, endColor] as CFArray, locations: [0.0, 1.0])!
        cg.drawLinearGradient(grad, start: tip, end: origin, options: [])
        cg.restoreGState()
    }

    let basePt = CGPoint(x: cx, y: cy - unit * 0.24)

    // Left tea leaf
    drawLeaf(
        origin: basePt,
        tip: CGPoint(x: cx - unit * 0.27, y: cy + unit * 0.15),
        ctrl1: CGPoint(x: cx - unit * 0.28, y: cy - unit * 0.12),
        ctrl2: CGPoint(x: cx - unit * 0.02, y: cy + unit * 0.08),
        startColor: CGColor(red: 0.65, green: 0.96, blue: 0.80, alpha: 0.95),
        endColor: CGColor(red: 0.30, green: 0.80, blue: 0.60, alpha: 0.95)
    )

    // Right tea leaf
    drawLeaf(
        origin: basePt,
        tip: CGPoint(x: cx + unit * 0.27, y: cy + unit * 0.15),
        ctrl1: CGPoint(x: cx + unit * 0.28, y: cy - unit * 0.12),
        ctrl2: CGPoint(x: cx + unit * 0.02, y: cy + unit * 0.08),
        startColor: CGColor(red: 0.65, green: 0.96, blue: 0.80, alpha: 0.95),
        endColor: CGColor(red: 0.30, green: 0.80, blue: 0.60, alpha: 0.95)
    )

    // Center tall sprout / bloom petal (brightest foreground element)
    drawLeaf(
        origin: CGPoint(x: cx, y: cy - unit * 0.25),
        tip: CGPoint(x: cx, y: cy + unit * 0.30),
        ctrl1: CGPoint(x: cx - unit * 0.19, y: cy + unit * 0.03),
        ctrl2: CGPoint(x: cx + unit * 0.19, y: cy + unit * 0.03),
        startColor: CGColor(red: 0.98, green: 1.00, blue: 0.97, alpha: 1.0),
        endColor: CGColor(red: 0.72, green: 0.97, blue: 0.84, alpha: 1.0)
    )

    // Delicate center vein line
    cg.saveGState()
    cg.setStrokeColor(CGColor(red: 0.06, green: 0.42, blue: 0.32, alpha: 0.45))
    cg.setLineWidth(max(1.0, s * 0.009))
    cg.setLineCap(.round)
    cg.move(to: CGPoint(x: cx, y: cy - unit * 0.20))
    cg.addLine(to: CGPoint(x: cx, y: cy + unit * 0.15))
    cg.strokePath()
    cg.restoreGState()

    // Crisp inner glass rim highlight
    cg.addPath(squircle)
    cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.18))
    cg.setLineWidth(max(1.5, s * 0.008))
    cg.strokePath()

    cg.restoreGState()
    NSGraphicsContext.restoreGraphicsState()
    return rep
}

func savePNG(_ rep: NSBitmapImageRep, to url: URL) throws {
    let data = rep.representation(using: .png, properties: [:])!
    try data.write(to: url)
}

let icon1024 = renderIcon(size: 1024)
try savePNG(icon1024, to: assetsDir.appendingPathComponent("icon-1024.png"))

let icon512 = renderIcon(size: 512)
try savePNG(icon512, to: assetsDir.appendingPathComponent("icon.png"))

// Build macOS .icns via iconutil
let iconsetDir = URL(fileURLWithPath: NSTemporaryDirectory())
    .appendingPathComponent("Teabloom.iconset")
try? fileManager.removeItem(at: iconsetDir)
try fileManager.createDirectory(at: iconsetDir, withIntermediateDirectories: true)

let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, pxSize) in specs {
    let rep = renderIcon(size: pxSize)
    try savePNG(rep, to: iconsetDir.appendingPathComponent(name))
}

let proc = Process()
proc.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
proc.arguments = [
    "-c", "icns",
    iconsetDir.path,
    "-o", assetsDir.appendingPathComponent("AppIcon.icns").path,
]
try proc.run()
proc.waitUntilExit()
try? fileManager.removeItem(at: iconsetDir)

guard proc.terminationStatus == 0 else {
    fputs("iconutil failed with status \(proc.terminationStatus)\n", stderr)
    exit(1)
}
print("Generated assets/icon.png, assets/icon-1024.png, and assets/AppIcon.icns")
