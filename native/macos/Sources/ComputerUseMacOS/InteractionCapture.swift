import CoreGraphics
import Foundation
import GRPCCore
import Synchronization

struct DisplayGeometry: Equatable, Sendable {
    let id: CGDirectDisplayID
    let bounds: CGRect
    let rotation: Double
    let pixelWidth: Int
    let pixelHeight: Int
}

struct DisplayLayout: Equatable, Sendable {
    private static let epoch = Mutex(UInt64(0))
    private static let callback: CGDisplayReconfigurationCallBack = { _, _, _ in
        epoch.withLock { $0 &+= 1 }
    }

    let generation: UInt64
    let displays: [DisplayGeometry]

    static func startTracking() -> Bool {
        CGDisplayRegisterReconfigurationCallback(callback, nil) == .success
    }

    static func stopTracking() {
        CGDisplayRemoveReconfigurationCallback(callback, nil)
    }

    static func current() throws -> Self {
        let generation = epoch.withLock { $0 }
        var count: UInt32 = 0
        guard CGGetActiveDisplayList(0, nil, &count) == .success, count > 0 else { throw unavailable }
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
        guard CGGetActiveDisplayList(count, &ids, &count) == .success else { throw unavailable }
        let displays = ids.prefix(Int(count)).sorted().map {
            DisplayGeometry(
                id: $0, bounds: CGDisplayBounds($0), rotation: CGDisplayRotation($0),
                pixelWidth: CGDisplayPixelsWide($0), pixelHeight: CGDisplayPixelsHigh($0)
            )
        }
        guard generation == epoch.withLock({ $0 }) else { throw unavailable }
        return Self(generation: generation, displays: displays)
    }

    static var unavailable: RPCError {
        RPCError(code: .failedPrecondition, message: "Capture display or layout changed; take a new capture")
    }
}

struct CaptureGeometry: Equatable, Sendable {
    let layout: DisplayLayout
    let display: DisplayGeometry
    let width: Int
    let height: Int

    func point(_ point: ComputerUse_V1_Point) throws -> CGPoint {
        guard Int(point.x) < width, Int(point.y) < height else {
            throw RPCError(code: .invalidArgument, message: "Point is outside the image")
        }
        return CGPoint(
            x: display.bounds.minX + (Double(point.x) + 0.5) * display.bounds.width / Double(width),
            y: display.bounds.minY + (Double(point.y) + 0.5) * display.bounds.height / Double(height)
        )
    }
}

struct CaptureRegion: Sendable {
    let x: Int
    let y: Int
    let width: Int
    let height: Int

    init(_ rect: ComputerUse_V1_CaptureRect, geometry: CaptureGeometry) throws {
        (x, y, width, height) = (Int(rect.x), Int(rect.y), Int(rect.width), Int(rect.height))
        guard width > 0, height > 0, x + width <= geometry.width, y + height <= geometry.height else {
            throw RPCError(code: .invalidArgument, message: "Region must be nonempty and inside the capture")
        }
    }
}

struct CaptureFrame: Sendable {
    static let maxBytes = 256 * 1024 * 1024
    let geometry: CaptureGeometry
    let pixels: Data

    init(geometry: CaptureGeometry, pixels: Data) {
        self.geometry = geometry
        self.pixels = pixels
    }

    init(geometry: CaptureGeometry, image: CGImage) throws {
        let bytes = try Self.byteCount(width: geometry.width, height: geometry.height)
        var pixels = Data(count: bytes)
        let rendered = pixels.withUnsafeMutableBytes { (buffer: UnsafeMutableRawBufferPointer) -> Bool in
            guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
                  let context = CGContext(
                    data: buffer.baseAddress, width: geometry.width, height: geometry.height,
                    bitsPerComponent: 8, bytesPerRow: geometry.width * 4, space: colorSpace,
                    bitmapInfo: CGBitmapInfo.byteOrder32Big.rawValue | CGImageAlphaInfo.noneSkipLast.rawValue
                  ) else { return false }
            context.setBlendMode(.copy)
            context.draw(image, in: CGRect(x: 0, y: 0, width: geometry.width, height: geometry.height))
            return true
        }
        guard rendered else { throw RPCError(code: .internalError, message: "Could not decode display pixels") }
        self.init(geometry: geometry, pixels: pixels)
    }

    static func byteCount(width: Int, height: Int) throws -> Int {
        guard width > 0, height > 0, width <= maxBytes / 4 / height else {
            throw RPCError(code: .resourceExhausted, message: "Decoded display frame is too large")
        }
        return width * height * 4
    }

    func changedPercentage(from baseline: Self, in region: CaptureRegion) throws -> Double {
        guard geometry == baseline.geometry else { throw DisplayLayout.unavailable }
        let changed = try pixels.withUnsafeBytes { (current: UnsafeRawBufferPointer) in
            try baseline.pixels.withUnsafeBytes { (before: UnsafeRawBufferPointer) in
                var count = 0
                for y in region.y..<(region.y + region.height) {
                    try Task.checkCancellation()
                    var i = (y * geometry.width + region.x) * 4
                    for _ in 0..<region.width {
                        if current[i] != before[i] || current[i + 1] != before[i + 1] || current[i + 2] != before[i + 2] {
                            count += 1
                        }
                        i += 4
                    }
                }
                return count
            }
        }
        return Double(changed) * 100 / Double(region.width * region.height)
    }
}

struct CaptureCache {
    private var frames: [(id: String, frame: CaptureFrame)] = []
    private var bytes = 0
    var maxFrames = 8
    var maxBytes = CaptureFrame.maxBytes

    mutating func save(_ frame: CaptureFrame) -> ComputerUse_V1_CaptureRef {
        let id = UUID().uuidString
        frames.append((id, frame))
        bytes += frame.pixels.count
        while frames.count > maxFrames || bytes > maxBytes {
            bytes -= frames.removeFirst().frame.pixels.count
        }
        var ref = ComputerUse_V1_CaptureRef()
        ref.captureID = id
        ref.width = UInt32(frame.geometry.width)
        ref.height = UInt32(frame.geometry.height)
        return ref
    }

    mutating func find(_ id: String) throws -> CaptureFrame {
        try InteractionValidation.id(id)
        guard let index = frames.firstIndex(where: { $0.id == id }) else {
            throw RPCError(code: .failedPrecondition, message: "Unknown or expired capture ID; take a new capture")
        }
        let entry = frames.remove(at: index)
        frames.append(entry)
        return entry.frame
    }
}
