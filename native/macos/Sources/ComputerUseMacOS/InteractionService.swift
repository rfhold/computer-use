import CoreGraphics
import Foundation
import GRPCCore

enum InteractionValidation {
    static func id(_ value: String) throws {
        guard (1...256).contains(value.utf8.count) else { throw invalid("Expected an ID of 1 to 256 UTF-8 bytes") }
    }

    static func timeout(_ value: UInt32?) throws -> UInt32 {
        let value = value ?? 5_000
        guard (1...60_000).contains(value) else { throw invalid("Expected a timeout of 1 to 60000 ms") }
        return value
    }

    static func invalid(_ message: String) -> RPCError {
        RPCError(code: .invalidArgument, message: message)
    }
}

struct InteractionClock: Sendable {
    var now: @Sendable () -> ContinuousClock.Instant = { ContinuousClock.now }
    var sleepUntil: @Sendable (ContinuousClock.Instant) async throws -> Void = { try await ContinuousClock().sleep(until: $0) }
}

@MainActor
final class DesktopInteraction {
    private static let windowCapturePrefix = "window-"

    private let screenAllowed: () -> Bool
    private let layout: () throws -> DisplayLayout
    private let focusedDisplay: @MainActor ([CGDirectDisplayID]) -> CGDirectDisplayID?
    private let image: @MainActor (CGDirectDisplayID) async throws -> CGImage
    private let windowImage: @MainActor () async throws -> CGImage
    private let clock: InteractionClock
    private let input: InteractionInput
    private let tracksDisplays: Bool
    private var cache = CaptureCache()
    private var observing = 0
    private var waiting = 0

    init(
        screenAllowed: @escaping () -> Bool = CGPreflightScreenCaptureAccess,
        layout: @escaping () throws -> DisplayLayout = DisplayLayout.current,
        focusedDisplay: @escaping @MainActor ([CGDirectDisplayID]) -> CGDirectDisplayID? = Screenshot.focusedDisplay,
        image: @escaping @MainActor (CGDirectDisplayID) async throws -> CGImage = {
            try await Screenshot.captureImage(.focusedScreen, displayID: $0)
        },
        windowImage: @escaping @MainActor () async throws -> CGImage = {
            try await Screenshot.captureImage(.focusedWindow)
        },
        clock: InteractionClock = InteractionClock(),
        input: InteractionInput, tracksDisplays: Bool = true
    ) {
        self.screenAllowed = screenAllowed
        self.layout = layout
        self.focusedDisplay = focusedDisplay
        self.image = image
        self.windowImage = windowImage
        self.clock = clock
        self.input = input
        self.tracksDisplays = tracksDisplays
    }

    func capabilities() -> ComputerUse_V1_GetCapabilitiesResponse {
        let screen = screenAllowed()
        let events = input.isAllowed
        var result = ComputerUse_V1_GetCapabilitiesResponse()
        result.captureFocusedScreen = !tracksDisplays ? .unsupported : screen ? .supported : .requiresPermission
        result.waitFocusedScreen = result.captureFocusedScreen
        result.pointerFocusedScreen = !tracksDisplays ? .unsupported : screen && events ? .supported : .requiresPermission
        result.pointerHold = result.pointerFocusedScreen
        result.pressKeys = events ? .supported : .requiresPermission
        result.keyHold = result.pressKeys
        result.typeText = result.pressKeys
        result.captureFocusedWindow = screen ? .supported : .requiresPermission
        result.waitFocusedWindow = .unsupported
        result.pointerFocusedWindow = .unsupported
        result.clipboardPaste = .unsupported
        return result
    }

    func capture(_ request: ComputerUse_V1_CaptureRequest) async throws -> ComputerUse_V1_CaptureResponse {
        let deadline = clock.now() + .seconds(8)
        switch request.target {
        case .focusedScreen: break
        case .focusedWindow: return try await captureWindow(until: deadline)
        default: throw InteractionValidation.invalid("Expected a focused display or window")
        }
        try requireDisplayCapture()
        let initial = try layout()
        guard let id = focusedDisplay(initial.displays.map(\.id)),
              let display = initial.displays.first(where: { $0.id == id }) else { throw DisplayLayout.unavailable }
        let (frame, png) = try await observe(until: deadline) {
            let (geometry, image) = try await self.sample(display, layout: initial)
            return try await Self.compute {
                (try CaptureFrame(geometry: geometry, image: image), try Screenshot.encodePNG(image))
            }
        }
        try verify(frame.geometry.layout)
        try Task.checkCancellation()
        var response = ComputerUse_V1_CaptureResponse()
        response.capture = cache.save(frame)
        response.png = png
        return response
    }

    private func captureWindow(until deadline: ContinuousClock.Instant) async throws -> ComputerUse_V1_CaptureResponse {
        try requireScreenPermission()
        let (ref, png) = try await observe(until: deadline) {
            let bitmap: CGImage
            do {
                bitmap = try await self.windowImage()
            } catch {
                try Task.checkCancellation()
                try self.requireScreenPermission()
                throw error
            }
            guard let width = UInt32(exactly: bitmap.width), width > 0,
                  let height = UInt32(exactly: bitmap.height), height > 0 else {
                throw RPCError(code: .failedPrecondition, message: "The window has no valid image dimensions")
            }
            let png = try await Self.compute { try Screenshot.encodePNG(bitmap) }
            let ref = ComputerUse_V1_CaptureRef.with {
                $0.captureID = Self.windowCapturePrefix + UUID().uuidString
                $0.width = width
                $0.height = height
            }
            return (ref, png)
        }
        try requireScreenPermission()
        return .with {
            $0.capture = ref
            $0.png = png
        }
    }

    func performAction(_ request: ComputerUse_V1_PerformActionRequest) async throws -> ComputerUse_V1_PerformActionResponse {
        try await input.perform(request) { id in
            let geometry = try self.displayFrame(id).geometry
            try self.verify(geometry.layout)
            return geometry
        } verify: { geometry in
            try self.requireDisplayCapture()
            try self.verify(geometry.layout)
        }
    }

    func waitForChange(_ request: ComputerUse_V1_WaitForChangeRequest) async throws -> ComputerUse_V1_WaitForChangeResponse {
        let started = clock.now()
        let deadline = started + .milliseconds(try InteractionValidation.timeout(request.hasTimeoutMs ? request.timeoutMs : nil))
        let threshold = request.minChangedPct
        guard request.hasRegion, threshold.isFinite, threshold > 0, threshold <= 100 else {
            throw InteractionValidation.invalid("Expected a region and a finite change percentage in (0, 100]")
        }
        let baseline = try displayFrame(request.baselineCaptureID)
        let geometry = baseline.geometry
        let region = try CaptureRegion(request.region, geometry: geometry)
        guard waiting < 2 else { throw Self.observationLimit }
        waiting += 1
        defer { waiting -= 1 }

        var measured: Double?
        func result(_ outcome: ComputerUse_V1_WaitOutcome, frame: CaptureFrame? = nil) -> ComputerUse_V1_WaitForChangeResponse {
            var response = ComputerUse_V1_WaitForChangeResponse()
            response.outcome = outcome
            if let measured { response.changedPct = measured }
            if let frame { response.capture = cache.save(frame) }
            let elapsed = started.duration(to: clock.now()).components
            response.elapsedMs = UInt64(max(0, elapsed.seconds * 1_000 + elapsed.attoseconds / 1_000_000_000_000_000))
            return response
        }
        while clock.now() < deadline {
            try Task.checkCancellation()
            try requireDisplayCapture()
            let next = clock.now() + .milliseconds(100)
            do {
                let (frame, percentage) = try await observe(until: deadline) {
                    let (sample, image) = try await self.sample(geometry.display, layout: geometry.layout)
                    guard sample == geometry else { throw DisplayLayout.unavailable }
                    return try await Self.compute {
                        let frame = try CaptureFrame(geometry: sample, image: image)
                        return (frame, try frame.changedPercentage(from: baseline, in: region))
                    }
                }
                try verify(geometry.layout)
                measured = percentage
                if percentage >= threshold { return result(.changed, frame: frame) }
            } catch let error as RPCError {
                switch error.code {
                case .failedPrecondition: return result(.targetUnavailable)
                case .deadlineExceeded: return result(.timedOut)
                default: throw error
                }
            }
            try await clock.sleepUntil(min(next, deadline))
        }
        try Task.checkCancellation()
        return result(.timedOut)
    }

    func shutdown() { input.shutdown() }

    private func requireScreenPermission() throws {
        guard screenAllowed() else {
            throw RPCError(code: .permissionDenied, message: "Allow Screen & System Audio Recording for Computer Use")
        }
    }

    private func requireDisplayCapture() throws {
        guard tracksDisplays else {
            throw RPCError(code: .unimplemented, message: "Could not track macOS display changes")
        }
        try requireScreenPermission()
    }

    private func displayFrame(_ id: String) throws -> CaptureFrame {
        if id.hasPrefix(Self.windowCapturePrefix) {
            throw RPCError(code: .unimplemented, message: "Window captures do not support pointer input or visual waits on macOS")
        }
        try requireDisplayCapture()
        return try cache.find(id)
    }

    private func verify(_ baseline: DisplayLayout) throws {
        guard try layout() == baseline else { throw DisplayLayout.unavailable }
    }

    private func sample(_ display: DisplayGeometry, layout initial: DisplayLayout) async throws -> (CaptureGeometry, CGImage) {
        try verify(initial)
        let bitmap: CGImage
        do {
            bitmap = try await image(display.id)
        } catch {
            try Task.checkCancellation()
            try requireDisplayCapture()
            try verify(initial)
            throw error
        }
        try Task.checkCancellation()
        try requireDisplayCapture()
        try verify(initial)
        return (CaptureGeometry(layout: initial, display: display, width: bitmap.width, height: bitmap.height), bitmap)
    }

    private static var observationLimit: RPCError {
        RPCError(code: .resourceExhausted, message: "Too many concurrent visual observations")
    }

    private func observe<T: Sendable>(
        until deadline: ContinuousClock.Instant, _ operation: @escaping @MainActor () async throws -> T
    ) async throws -> T {
        try Task.checkCancellation()
        let timedOut = RPCError(code: .deadlineExceeded, message: "Visual observation timed out")
        guard clock.now() < deadline else { throw timedOut }
        guard observing < 3 else { throw Self.observationLimit }
        observing += 1
        let (stream, delivery) = AsyncStream<Result<T, any Error>>.makeStream(bufferingPolicy: .bufferingOldest(1))
        let work = Task {
            defer { observing -= 1 }
            do { delivery.yield(.success(try await operation())) }
            catch { delivery.yield(.failure(error)) }
            delivery.finish()
        }
        let timer = Task {
            do {
                try await clock.sleepUntil(deadline)
                delivery.yield(.failure(timedOut))
                delivery.finish()
            } catch {}
        }
        defer { work.cancel(); timer.cancel() }
        var iterator = stream.makeAsyncIterator()
        guard let result = await iterator.next() else { throw CancellationError() }
        try Task.checkCancellation()
        guard clock.now() < deadline else { throw timedOut }
        return try result.get()
    }

    private nonisolated static func compute<T: Sendable>(
        _ operation: @escaping @Sendable () throws -> T
    ) async throws -> T {
        try Task.checkCancellation()
        let worker = Task.detached(operation: operation)
        return try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
        }
    }
}

struct InteractionService: ComputerUse_V1_InteractionService.SimpleServiceProtocol {
    let desktop: DesktopInteraction

    func getCapabilities(
        request: ComputerUse_V1_GetCapabilitiesRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_GetCapabilitiesResponse {
        await desktop.capabilities()
    }

    func capture(request: ComputerUse_V1_CaptureRequest, context: ServerContext) async throws -> ComputerUse_V1_CaptureResponse {
        try await desktop.capture(request)
    }

    func waitForChange(
        request: ComputerUse_V1_WaitForChangeRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_WaitForChangeResponse {
        try await desktop.waitForChange(request)
    }

    func performAction(
        request: ComputerUse_V1_PerformActionRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_PerformActionResponse {
        try await desktop.performAction(request)
    }
}
