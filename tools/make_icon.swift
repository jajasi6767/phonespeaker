import AppKit
let size = 1024
let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let rect = NSRect(x: 0, y: 0, width: size, height: size)
NSGradient(starting: NSColor(srgbRed: 0.20, green: 0.85, blue: 0.76, alpha: 1), ending: NSColor(srgbRed: 0.03, green: 0.36, blue: 0.40, alpha: 1))!.draw(in: rect, angle: -60)
let config = NSImage.SymbolConfiguration(pointSize: 520, weight: .semibold).applying(.init(paletteColors: [.white, NSColor(srgbRed: 0.05, green: 0.42, blue: 0.45, alpha: 1)]))
let symbol = NSImage(systemSymbolName: "hifispeaker.fill", accessibilityDescription: nil)!.withSymbolConfiguration(config.applying(.preferringMulticolor()))!
let s = symbol.size
symbol.draw(in: NSRect(x: (CGFloat(size) - s.width) / 2, y: (CGFloat(size) - s.height) / 2, width: s.width, height: s.height))
NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
