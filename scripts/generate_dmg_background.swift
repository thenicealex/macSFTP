#!/usr/bin/env swift
// Renders the 1x and 2x macSFTP DMG installer background PNGs (Preset C:
// Minimal Classic, Blueprint #F3F6FA canvas, Editorial Serif heading).
//
// Canonical window size and icon coordinates live in `scripts/build_dmg.sh`,
// which invokes this script and passes matching arguments to both the renderer
// and Finder's AppleScript layout step. Keep defaults synchronized with
// `scripts/build_dmg.sh`.

import AppKit
import CoreGraphics
import Foundation

struct Config {
    var outputDir = ""
    var width = 660
    var height = 440
    var appX = 185.0
    var appY = 248.0
    var appsX = 475.0
    var appsY = 248.0
}

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("error: \(message)\n".utf8))
    exit(1)
}

func parseArgs() -> Config {
    var config = Config()
    let args = Array(CommandLine.arguments.dropFirst())
    var index = 0

    func requireValue(flag: String) -> String {
        guard index + 1 < args.count else {
            fail("missing value for \(flag)")
        }
        index += 1
        return args[index]
    }

    while index < args.count {
        let arg = args[index]
        switch arg {
        case "--output-dir":
            config.outputDir = requireValue(flag: arg)
        case "--width":
            guard let value = Int(requireValue(flag: arg)), value > 0 else {
                fail("--width must be a positive integer")
            }
            config.width = value
        case "--height":
            guard let value = Int(requireValue(flag: arg)), value > 0 else {
                fail("--height must be a positive integer")
            }
            config.height = value
        case "--app-x":
            guard let value = Double(requireValue(flag: arg)) else {
                fail("--app-x must be a number")
            }
            config.appX = value
        case "--app-y":
            guard let value = Double(requireValue(flag: arg)) else {
                fail("--app-y must be a number")
            }
            config.appY = value
        case "--apps-x":
            guard let value = Double(requireValue(flag: arg)) else {
                fail("--apps-x must be a number")
            }
            config.appsX = value
        case "--apps-y":
            guard let value = Double(requireValue(flag: arg)) else {
                fail("--apps-y must be a number")
            }
            config.appsY = value
        case "-h", "--help":
            print(
                "usage: generate_dmg_background.swift --output-dir <dir> "
                    + "[--width 660] [--height 440] "
                    + "[--app-x 185] [--app-y 248] [--apps-x 475] [--apps-y 248]"
            )
            exit(0)
        default:
            fail("unknown argument: \(arg)")
        }
        index += 1
    }

    if config.outputDir.isEmpty {
        fail("--output-dir is required")
    }
    return config
}

func srgbColor(r: CGFloat, g: CGFloat, b: CGFloat, a: CGFloat = 1.0) -> NSColor {
    NSColor(srgbRed: r / 255.0, green: g / 255.0, blue: b / 255.0, alpha: a)
}

func makeHeadingFont(size: CGFloat) -> NSFont {
    let base = NSFont.systemFont(ofSize: size, weight: .medium)
    if let descriptor = base.fontDescriptor.withDesign(.serif),
       let serifFont = NSFont(descriptor: descriptor, size: size)
    {
        return serifFont
    }
    if let georgia = NSFont(name: "Georgia", size: size) {
        return georgia
    }
    return base
}

func makeFooterFont(size: CGFloat) -> NSFont {
    if let menlo = NSFont(name: "Menlo-Regular", size: size) {
        return menlo
    }
    return NSFont.monospacedSystemFont(ofSize: size, weight: .regular)
}

func drawCenteredText(
    _ text: String,
    font: NSFont,
    color: NSColor,
    kern: CGFloat,
    canvasWidth: CGFloat,
    topY: CGFloat? = nil,
    centerY: CGFloat? = nil
) {
    let style = NSMutableParagraphStyle()
    style.alignment = .center
    let attributes: [NSAttributedString.Key: Any] = [
        .font: font,
        .foregroundColor: color,
        .kern: kern,
        .paragraphStyle: style,
    ]
    let attributed = NSAttributedString(string: text, attributes: attributes)
    let measured = attributed.size()
    let originY: CGFloat
    if let centerY {
        originY = centerY - (measured.height / 2.0)
    } else if let topY {
        originY = topY
    } else {
        originY = 0
    }
    let rect = NSRect(
        x: 0,
        y: originY,
        width: canvasWidth,
        height: ceil(measured.height) + 4.0
    )
    attributed.draw(in: rect)
}

func render(config: Config, scale: Int, colorSpace: CGColorSpace) -> Data {
    let width = config.width
    let height = config.height
    let pixelWidth = width * scale
    let pixelHeight = height * scale
    let canvasWidth = CGFloat(width)
    let canvasHeight = CGFloat(height)

    guard let context = CGContext(
        data: nil,
        width: pixelWidth,
        height: pixelHeight,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fail("failed to allocate \(pixelWidth)x\(pixelHeight) CGContext")
    }

    // Flip to top-left logical point coordinates so layout matches CSS/Finder.
    context.translateBy(x: 0, y: CGFloat(pixelHeight))
    context.scaleBy(x: CGFloat(scale), y: -CGFloat(scale))
    context.setAllowsAntialiasing(true)
    context.setShouldAntialias(true)
    context.setAllowsFontSmoothing(true)
    context.setShouldSmoothFonts(true)
    context.interpolationQuality = .high

    // `flipped: true` keeps NSAttributedString upright in the flipped CGContext.
    let nsContext = NSGraphicsContext(cgContext: context, flipped: true)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = nsContext

    // 1. Blueprint background fill (#F3F6FA)
    context.setFillColor(srgbColor(r: 243, g: 246, b: 250).cgColor)
    context.fill(CGRect(x: 0, y: 0, width: canvasWidth, height: canvasHeight))

    // 2. Soft sky-cobalt radial ambient glow behind macSFTP.app
    let glowColors = [
        srgbColor(r: 14, g: 165, b: 233, a: 0.16).cgColor,
        srgbColor(r: 14, g: 165, b: 233, a: 0.085).cgColor,
        srgbColor(r: 37, g: 99, b: 235, a: 0.025).cgColor,
        srgbColor(r: 14, g: 165, b: 233, a: 0.0).cgColor,
    ] as CFArray
    let glowLocations: [CGFloat] = [0.0, 0.45, 0.79, 1.0]
    if let gradient = CGGradient(
        colorsSpace: colorSpace,
        colors: glowColors,
        locations: glowLocations
    ) {
        let glowCenter = CGPoint(x: config.appX, y: config.appY)
        context.drawRadialGradient(
            gradient,
            startCenter: glowCenter,
            startRadius: 0,
            endCenter: glowCenter,
            endRadius: 164,
            options: [.drawsAfterEndLocation]
        )
    }

    // 3. Heading & subtitle
    drawCenteredText(
        "Install macSFTP",
        font: makeHeadingFont(size: 36.0),
        color: srgbColor(r: 20, g: 21, b: 25),
        kern: -0.72,
        canvasWidth: canvasWidth,
        topY: 66.0
    )
    drawCenteredText(
        "Drag to Applications",
        font: NSFont.systemFont(ofSize: 15.5, weight: .regular),
        color: srgbColor(r: 102, g: 106, b: 115),
        kern: -0.08,
        canvasWidth: canvasWidth,
        topY: 118.0
    )

    // 4. Calligraphic looping arrow centered between app and Applications icons
    let offsetX = CGFloat((config.appX + config.appsX) / 2.0 - 330.0)
    let offsetY = CGFloat((config.appY + config.appsY) / 2.0 - 248.0)

    func pt(_ x: CGFloat, _ y: CGFloat) -> NSPoint {
        NSPoint(x: x + offsetX, y: y + offsetY)
    }

    srgbColor(r: 26, g: 28, b: 32).setStroke()

    let shaft = NSBezierPath()
    shaft.lineWidth = 3.0
    shaft.lineCapStyle = .round
    shaft.lineJoinStyle = .round
    shaft.move(to: pt(268, 250))
    shaft.curve(to: pt(344, 232), controlPoint1: pt(302, 274), controlPoint2: pt(352, 262))
    shaft.curve(to: pt(317, 244), controlPoint1: pt(338, 210), controlPoint2: pt(312, 216))
    shaft.curve(to: pt(394, 251), controlPoint1: pt(323, 274), controlPoint2: pt(366, 262))
    shaft.stroke()

    let head = NSBezierPath()
    head.lineWidth = 3.0
    head.lineCapStyle = .round
    head.lineJoinStyle = .round
    head.move(to: pt(380, 241))
    head.line(to: pt(395, 251))
    head.line(to: pt(383, 263))
    head.stroke()

    // 5. Minimal monospace footer signature
    drawCenteredText(
        "macSFTP · Precision SFTP Client for macOS",
        font: makeFooterFont(size: 10.5),
        color: srgbColor(r: 100, g: 105, b: 115, a: 0.52),
        kern: 0.16,
        canvasWidth: canvasWidth,
        centerY: 404.0
    )

    NSGraphicsContext.restoreGraphicsState()

    guard let cgImage = context.makeImage() else {
        fail("failed to create CGImage at \(scale)x")
    }

    let rep = NSBitmapImageRep(cgImage: cgImage)
    // Explicitly record logical point size so 1x is 72 DPI and 2x is 144 DPI
    // for `tiffutil -cathidpicheck`.
    rep.size = NSSize(width: canvasWidth, height: canvasHeight)

    guard let pngData = rep.representation(using: .png, properties: [:]) else {
        fail("failed to encode PNG at \(scale)x")
    }
    return pngData
}

let config = parseArgs()
guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB) else {
    fail("sRGB color space unavailable")
}

let outputDirURL = URL(fileURLWithPath: config.outputDir, isDirectory: true)
do {
    try FileManager.default.createDirectory(at: outputDirURL, withIntermediateDirectories: true)
    let oneX = render(config: config, scale: 1, colorSpace: colorSpace)
    let twoX = render(config: config, scale: 2, colorSpace: colorSpace)
    try oneX.write(to: outputDirURL.appendingPathComponent("background.png"))
    try twoX.write(to: outputDirURL.appendingPathComponent("background@2x.png"))
} catch {
    fail("failed to write background PNGs: \(error.localizedDescription)")
}
