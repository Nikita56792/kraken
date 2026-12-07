#!/usr/bin/env swift
// Programmatically draws a strict, Apple HIG macOS system-utility style icon for Kraken
// (pure CoreGraphics vector geometry) and packs app/Resources/Kraken.icns.
//
// Aesthetic: inspired by Apple's Disk Utility / Activity Monitor / System Utilities —
// brushed graphite squircle tile, precision anodized aluminum disk platter, concentric
// compressed-sector arcs in refined Apple system blue/teal, and inward compression chevrons.
//
// Usage:
//   xcrun swift app/Resources/make-icon.swift [output.icns] [preview.png]

import AppKit
import CoreGraphics
import Foundation

func cgColor(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1.0) -> CGColor {
    CGColor(colorSpace: CGColorSpaceCreateDeviceRGB(), components: [r, g, b, a])!
}

func makeGradient(_ stops: [(CGFloat, CGColor)]) -> CGGradient {
    let colors = stops.map { $0.1 } as CFArray
    let locs = stops.map { $0.0 }
    return CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors, locations: locs)!
}

func addArcRing(
    to cg: CGContext,
    center: CGPoint,
    innerR: CGFloat,
    outerR: CGFloat,
    startDeg: CGFloat,
    endDeg: CGFloat
) {
    let s = startDeg * .pi / 180.0
    let e = endDeg * .pi / 180.0
    let p = CGMutablePath()
    p.addArc(center: center, radius: outerR, startAngle: s, endAngle: e, clockwise: false)
    p.addArc(center: center, radius: innerR, startAngle: e, endAngle: s, clockwise: true)
    p.closeSubpath()
    cg.addPath(p)
}

func renderIcon(px: Int) -> NSBitmapImageRep {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!
    rep.size = NSSize(width: px, height: px)

    NSGraphicsContext.saveGraphicsState()
    let nsCtx = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = nsCtx
    let cg = nsCtx.cgContext
    cg.setAllowsAntialiasing(true)
    cg.setShouldAntialias(true)
    cg.interpolationQuality = .high

    let scale = CGFloat(px) / 1024.0
    cg.scaleBy(x: scale, y: scale)

    // 1. Apple macOS HIG squircle tile: 824x824 centered inside 1024x1024.
    let inset: CGFloat = 100.0
    let tile = CGRect(x: inset, y: inset, width: 1024.0 - inset * 2, height: 1024.0 - inset * 2)
    let cornerR: CGFloat = tile.width * 0.2237
    let tilePath = CGPath(roundedRect: tile, cornerWidth: cornerR, cornerHeight: cornerR, transform: nil)

    // Standard Apple macOS soft drop shadow.
    if px >= 32 {
        cg.saveGState()
        cg.setShadow(offset: CGSize(width: 0, height: -12), blur: 24, color: cgColor(0, 0, 0, 0.34))
        cg.addPath(tilePath)
        cg.setFillColor(cgColor(0.14, 0.15, 0.18, 1.0))
        cg.fillPath()
        cg.restoreGState()
    }

    cg.saveGState()
    cg.addPath(tilePath)
    cg.clip()

    // 2. Refined Apple brushed-silver / light-aluminum chassis frame (like Disk Utility / Finder),
    // framing an inset dark space-gray precision display/drive surface.
    let outerChassisGrad = makeGradient([
        (0.0, cgColor(0.76, 0.78, 0.82, 1.0)),
        (0.45, cgColor(0.88, 0.90, 0.93, 1.0)),
        (1.0, cgColor(0.96, 0.97, 0.985, 1.0)),
    ])
    cg.drawLinearGradient(
        outerChassisGrad,
        start: CGPoint(x: 512, y: tile.minY),
        end: CGPoint(x: 512, y: tile.maxY),
        options: []
    )

    // Inset dark anodized graphite face (Apple Terminal / Activity Monitor / Pro Drive aesthetic).
    let faceInset: CGFloat = 34.0
    let faceRect = tile.insetBy(dx: faceInset, dy: faceInset)
    let faceR: CGFloat = cornerR - faceInset * 0.78
    let facePath = CGPath(roundedRect: faceRect, cornerWidth: faceR, cornerHeight: faceR, transform: nil)

    // Subtle inset recess highlight at bottom of inner bezel.
    cg.saveGState()
    cg.addPath(facePath)
    cg.setShadow(offset: CGSize(width: 0, height: -2), blur: 4, color: cgColor(1, 1, 1, 0.65))
    cg.setFillColor(cgColor(0.10, 0.115, 0.14, 1.0))
    cg.fillPath()
    cg.restoreGState()

    cg.saveGState()
    cg.addPath(facePath)
    cg.clip()

    let faceGrad = makeGradient([
        (0.0, cgColor(0.085, 0.098, 0.122, 1.0)),
        (0.55, cgColor(0.125, 0.142, 0.172, 1.0)),
        (1.0, cgColor(0.175, 0.195, 0.230, 1.0)),
    ])
    cg.drawLinearGradient(
        faceGrad,
        start: CGPoint(x: 512, y: faceRect.minY),
        end: CGPoint(x: 512, y: faceRect.maxY),
        options: []
    )

    // Subtle top overhead reflection on the graphite face.
    let topSheen = makeGradient([
        (0.0, cgColor(1, 1, 1, 0.08)),
        (1.0, cgColor(1, 1, 1, 0.0)),
    ])
    cg.drawLinearGradient(
        topSheen,
        start: CGPoint(x: 512, y: faceRect.maxY),
        end: CGPoint(x: 512, y: faceRect.midY + 60),
        options: []
    )

    let center = CGPoint(x: 512, y: 512)

    // 3. Precision machined outer disk track (subtle dark recessed groove).
    let trackOuter: CGFloat = 296
    let trackInner: CGFloat = 178
    cg.saveGState()
    let trackPath = CGMutablePath()
    trackPath.addEllipse(in: CGRect(x: center.x - trackOuter, y: center.y - trackOuter, width: trackOuter * 2, height: trackOuter * 2))
    trackPath.addEllipse(in: CGRect(x: center.x - trackInner, y: center.y - trackInner, width: trackInner * 2, height: trackInner * 2))
    cg.addPath(trackPath)
    cg.setFillColor(cgColor(0.055, 0.065, 0.085, 0.85))
    cg.fillPath(using: .evenOdd)
    cg.restoreGState()

    // Fine hairline technical rings (Apple precision instrument look).
    for r in [trackOuter, trackInner] {
        cg.saveGState()
        cg.setLineWidth(2.0)
        cg.setStrokeColor(cgColor(1, 1, 1, 0.10))
        cg.addEllipse(in: CGRect(x: center.x - r, y: center.y - r, width: r * 2, height: r * 2))
        cg.strokePath()
        cg.restoreGState()
    }

    // 4. Segmented Storage & Compression Ring (clean macOS Sunburst / Storage Gauge motif).
    // Main compressed-data arc (~240 deg) in refined Apple System Blue -> Teal -> Green,
    // plus secondary metallic silver arc (~96 deg) representing reclaimed/free space.
    let arcOuter: CGFloat = 282
    let arcInner: CGFloat = 194

    // Primary active compressed-storage arc (from -20 deg to +216 deg).
    cg.saveGState()
    cg.setShadow(offset: CGSize(width: 0, height: -4), blur: 10, color: cgColor(0, 0, 0, 0.35))
    addArcRing(to: cg, center: center, innerR: arcInner, outerR: arcOuter, startDeg: -16, endDeg: 214)
    cg.setFillColor(cgColor(0.12, 0.68, 0.72, 1.0))
    cg.fillPath()
    cg.restoreGState()

    cg.saveGState()
    addArcRing(to: cg, center: center, innerR: arcInner, outerR: arcOuter, startDeg: -16, endDeg: 214)
    cg.clip()
    let activeGrad = makeGradient([
        (0.0, cgColor(0.04, 0.52, 1.00, 1.0)),  // Apple System Blue (#0A84FF)
        (0.52, cgColor(0.19, 0.69, 0.78, 1.0)), // Apple System Teal (#30B0C7)
        (1.0, cgColor(0.19, 0.82, 0.45, 1.0)),  // Apple System Green (#30D158)
    ])
    cg.drawLinearGradient(
        activeGrad,
        start: CGPoint(x: center.x - arcOuter, y: center.y - arcOuter * 0.4),
        end: CGPoint(x: center.x + arcOuter, y: center.y + arcOuter * 0.8),
        options: []
    )
    // Crisp top bevel specular along active arc.
    cg.setLineWidth(3.0)
    cg.setStrokeColor(cgColor(1, 1, 1, 0.28))
    addArcRing(to: cg, center: center, innerR: arcInner + 1.5, outerR: arcOuter - 1.5, startDeg: -16, endDeg: 214)
    cg.strokePath()
    cg.restoreGState()

    // Secondary satin-aluminum arc (reclaimed / free space segment, from 226 deg to 332 deg).
    cg.saveGState()
    addArcRing(to: cg, center: center, innerR: arcInner, outerR: arcOuter, startDeg: 226, endDeg: 332)
    cg.clip()
    let silverArcGrad = makeGradient([
        (0.0, cgColor(0.42, 0.46, 0.52, 1.0)),
        (1.0, cgColor(0.68, 0.72, 0.78, 1.0)),
    ])
    cg.drawLinearGradient(
        silverArcGrad,
        start: CGPoint(x: center.x, y: center.y - arcOuter),
        end: CGPoint(x: center.x, y: center.y),
        options: []
    )
    cg.restoreGState()

    // 5. Precision machined aluminum center hub (disk spindle).
    let hubR: CGFloat = 148
    let hubRect = CGRect(x: center.x - hubR, y: center.y - hubR, width: hubR * 2, height: hubR * 2)
    cg.saveGState()
    cg.setShadow(offset: CGSize(width: 0, height: -8), blur: 16, color: cgColor(0, 0, 0, 0.48))
    cg.addEllipse(in: hubRect)
    cg.setFillColor(cgColor(0.84, 0.86, 0.90, 1.0))
    cg.fillPath()
    cg.restoreGState()

    cg.saveGState()
    cg.addEllipse(in: hubRect)
    cg.clip()
    let hubGrad = makeGradient([
        (0.0, cgColor(0.72, 0.75, 0.80, 1.0)),
        (0.50, cgColor(0.88, 0.90, 0.93, 1.0)),
        (1.0, cgColor(0.97, 0.98, 0.99, 1.0)),
    ])
    cg.drawLinearGradient(
        hubGrad,
        start: CGPoint(x: center.x, y: hubRect.minY),
        end: CGPoint(x: center.x, y: hubRect.maxY),
        options: []
    )
    cg.restoreGState()

    // Crisp dark inner ring on hub.
    cg.saveGState()
    cg.setLineWidth(2.5)
    cg.setStrokeColor(cgColor(1, 1, 1, 0.75))
    cg.addEllipse(in: hubRect.insetBy(dx: 1.5, dy: 1.5))
    cg.strokePath()
    cg.restoreGState()

    // 6. Strict geometric compression mark inside the silver hub:
    // Two opposed precision inward-pointing chevrons (top pointing down, bottom pointing up)
    // meeting at a crisp horizontal compression bar — instant visual read for data compression.
    cg.saveGState()
    cg.setLineCap(.round)
    cg.setLineJoin(.round)
    cg.setLineWidth(20.0)
    cg.setStrokeColor(cgColor(0.11, 0.13, 0.165, 1.0))

    // Top inward chevron (pointing down toward center).
    cg.move(to: CGPoint(x: center.x - 50, y: center.y + 66))
    cg.addLine(to: CGPoint(x: center.x, y: center.y + 22))
    cg.addLine(to: CGPoint(x: center.x + 50, y: center.y + 66))
    cg.strokePath()

    // Bottom inward chevron (pointing up toward center).
    cg.move(to: CGPoint(x: center.x - 50, y: center.y - 66))
    cg.addLine(to: CGPoint(x: center.x, y: center.y - 22))
    cg.addLine(to: CGPoint(x: center.x + 50, y: center.y - 66))
    cg.strokePath()

    // Center accent compression line in Apple System Blue/Teal.
    cg.setLineWidth(14.0)
    cg.setStrokeColor(cgColor(0.04, 0.52, 0.96, 1.0))
    cg.move(to: CGPoint(x: center.x - 54, y: center.y))
    cg.addLine(to: CGPoint(x: center.x + 54, y: center.y))
    cg.strokePath()
    cg.restoreGState()

    // Subtle corner hardware screws / precision dots on the outer brushed aluminum bezel
    // (signature detail of Apple Disk Utility / hardware icons — omitted at 16px).
    cg.restoreGState() // end face clip

    if px >= 64 {
        let dotOff: CGFloat = 17.0
        let dotR: CGFloat = 6.5
        let corners = [
            CGPoint(x: tile.minX + 74, y: tile.maxY - 74),
            CGPoint(x: tile.maxX - 74, y: tile.maxY - 74),
            CGPoint(x: tile.minX + 74, y: tile.minY + 74),
            CGPoint(x: tile.maxX - 74, y: tile.minY + 74),
        ]
        let _ = dotOff
        for pt in corners {
            let r = CGRect(x: pt.x - dotR, y: pt.y - dotR, width: dotR * 2, height: dotR * 2)
            cg.saveGState()
            cg.addEllipse(in: r)
            cg.setFillColor(cgColor(0.55, 0.58, 0.63, 0.65))
            cg.fillPath()
            cg.restoreGState()
        }
    }

    // 7. Crisp inner hairline highlight along outer aluminum squircle.
    let rimRect = tile.insetBy(dx: 1.5, dy: 1.5)
    let rimPath = CGPath(roundedRect: rimRect, cornerWidth: cornerR - 1.5, cornerHeight: cornerR - 1.5, transform: nil)
    cg.saveGState()
    cg.addPath(rimPath)
    cg.setLineWidth(3.0)
    cg.setStrokeColor(cgColor(1.0, 1.0, 1.0, 0.62))
    cg.strokePath()
    cg.restoreGState()

    cg.restoreGState() // end tile clip
    NSGraphicsContext.restoreGraphicsState()
    return rep
}

func writePNG(_ rep: NSBitmapImageRep, to path: String) throws {
    guard let data = rep.representation(using: .png, properties: [:]) else {
        throw NSError(domain: "make-icon", code: 1, userInfo: [NSLocalizedDescriptionKey: "PNG encoding failed"])
    }
    try data.write(to: URL(fileURLWithPath: path))
}

let args = CommandLine.arguments
let outIcns = args.count > 1 ? args[1] : "app/Resources/Kraken.icns"
let previewPng = args.count > 2 ? args[2] : nil

let fm = FileManager.default
let tmp = NSTemporaryDirectory() + "kraken-iconset-\(ProcessInfo.processInfo.processIdentifier)"
let iconset = tmp + "/Kraken.iconset"
try? fm.removeItem(atPath: tmp)
try fm.createDirectory(atPath: iconset, withIntermediateDirectories: true)
defer { try? fm.removeItem(atPath: tmp) }

let specs: [(Int, String)] = [
    (16,   "icon_16x16.png"),
    (32,   "icon_16x16@2x.png"),
    (32,   "icon_32x32.png"),
    (64,   "icon_32x32@2x.png"),
    (128,  "icon_128x128.png"),
    (256,  "icon_128x128@2x.png"),
    (256,  "icon_256x256.png"),
    (512,  "icon_256x256@2x.png"),
    (512,  "icon_512x512.png"),
    (1024, "icon_512x512@2x.png"),
]

var rendered: [Int: NSBitmapImageRep] = [:]
for (px, name) in specs {
    let rep = rendered[px] ?? {
        let r = renderIcon(px: px)
        rendered[px] = r
        return r
    }()
    try writePNG(rep, to: iconset + "/" + name)
}

if let preview = previewPng, let rep1024 = rendered[1024] {
    try writePNG(rep1024, to: preview)
}

let proc = Process()
proc.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
proc.arguments = ["-c", "icns", iconset, "-o", outIcns]
try proc.run()
proc.waitUntilExit()
if proc.terminationStatus != 0 {
    fputs("iconutil failed with status \(proc.terminationStatus)\n", stderr)
    exit(proc.terminationStatus)
}
print("generated \(outIcns)")
