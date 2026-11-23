import CoreGraphics
import Foundation
import GRPCCore
import SwiftProtobuf
import Testing
@testable import ComputerUseMacOS

struct CaptureTests {
    @Test func pixelCentersOnMixedScaleDisplays() throws {
        let display = DisplayGeometry(id: 1, bounds: CGRect(x: -100, y: -50, width: 100, height: 50),
                                      rotation: 0, pixelWidth: 200, pixelHeight: 100)
        let primary = DisplayGeometry(id: 2, bounds: CGRect(x: 0, y: 0, width: 50, height: 25),
                                      rotation: 0, pixelWidth: 50, pixelHeight: 25)
        let layout = DisplayLayout(generation: 0, displays: [display, primary])
        let geometry = CaptureGeometry(layout: layout, display: display, width: 200, height: 100)
        let standard = CaptureGeometry(layout: layout, display: primary, width: 50, height: 25)
        var pixel = ComputerUse_V1_Point()
        #expect(try geometry.point(pixel) == CGPoint(x: -99.75, y: -49.75))
        #expect(try standard.point(pixel) == CGPoint(x: 0.5, y: 0.5))
        pixel.x = 199
        pixel.y = 99
        #expect(try geometry.point(pixel) == CGPoint(x: -0.25, y: -0.25))
        pixel.x = 200
        #expect(throws: RPCError.self) { try geometry.point(pixel) }
    }

    @Test func cacheEvictsByCountAndBytes() throws {
        let frame = try CaptureFrame(geometry: fixtureGeometry(), image: bitmap(top: 255))
        var cache = CaptureCache()
        cache.maxFrames = 2
        let first = cache.save(frame)
        let second = cache.save(frame)
        _ = try cache.find(first.captureID)
        let third = cache.save(frame)
        #expect(throws: RPCError.self) { try cache.find(second.captureID) }
        #expect(try cache.find(first.captureID).geometry == frame.geometry)
        cache.maxBytes = frame.pixels.count
        let fourth = cache.save(frame)
        #expect(throws: RPCError.self) { try cache.find(third.captureID) }
        #expect(throws: RPCError.self) { try cache.find(first.captureID) }
        #expect(try cache.find(fourth.captureID).geometry == frame.geometry)
    }

    @Test func differencesUseTopLeftRGBNotPadding() throws {
        let geometry = fixtureGeometry()
        let before = try CaptureFrame(geometry: geometry, image: bitmap(top: 0))
        let after = try CaptureFrame(geometry: geometry, image: bitmap(top: 255))
        let top = try CaptureRegion(.with { $0.width = 1; $0.height = 1 }, geometry: geometry)
        let bottom = try CaptureRegion(.with { $0.y = 1; $0.width = 1; $0.height = 1 }, geometry: geometry)
        #expect(try after.changedPercentage(from: before, in: top) == 100)
        #expect(try after.changedPercentage(from: before, in: bottom) == 0)
        var paddingOnly = before.pixels
        paddingOnly[3] ^= 255
        #expect(try CaptureFrame(geometry: geometry, pixels: paddingOnly).changedPercentage(from: before, in: top) == 0)
        #expect(throws: RPCError.self) {
            try CaptureRegion(.with { $0.x = .max; $0.width = .max; $0.height = 1 }, geometry: geometry)
        }
    }
}

@MainActor
struct ServiceTests {
    @Test func clipboardCopyReadAndPaste() async throws {
        let sink = FakeSink()
        let input = InteractionInput(sink: sink) { name in
            if name == "Meta" { return DesktopKey(code: 55, modifier: .command) }
            #expect(name == "v")
            return DesktopKey(code: 9)
        }
        var clipboard: String?
        var writes = 0
        let desktop = DesktopActions(input: input, read: { clipboard }, write: {
            clipboard = $0
            writes += 1
        })
        #expect(try !desktop.readText().hasText)
        try desktop.copy("café")
        #expect(try desktop.readText().text == "café")
        sink.allowed = false
        #expect(desktop.capabilities().clipboardPaste == .requiresPermission)
        await expectCode(.permissionDenied) { try await desktop.paste("not written") }
        #expect(writes == 1 && sink.events.isEmpty)
        sink.allowed = true
        #expect(try await desktop.paste(nil).outcome == .dispatched)
        #expect(writes == 1)
        #expect(sink.events.map(\.event) == [.key(55, down: true), .key(9, down: true), .key(9, down: false), .key(55, down: false)])
        #expect(try await desktop.paste("").outcome == .dispatched)
        #expect(writes == 2 && clipboard == "")
        #expect(try desktop.readText().hasText)
        await expectCode(.invalidArgument) { try desktop.copy(String(repeating: "é", count: 32_769)) }
        #expect(writes == 2)
        sink.failOn = .key(55, down: true)
        #expect(try await desktop.paste("written").outcome == .partial)
        #expect(clipboard == "written")
    }

    @Test func osOpenValidatesAndRoutesTargets() async throws {
        let app = URL(fileURLWithPath: "/fixture/Example.app")
        var opened: [URL] = []
        let desktop = DesktopActions(input: InteractionInput(sink: FakeSink()), resolveApp: {
            $0 == "com.example.App" ? app : nil
        }, open: { opened.append($0); return true })
        try desktop.openTarget(.url("https://example.com/a"))
        try desktop.openTarget(.path("/private/tmp"))
        try desktop.openTarget(.bundleID("com.example.App"))
        #expect(opened.count == 3)
        #expect(opened.first?.host == "example.com")
        #expect(opened.dropFirst().first?.path == "/private/tmp")
        #expect(opened.last == app)
        for target: ComputerUse_V1_OsOpenRequest.OneOf_Target? in [
            nil, .url("file:///etc/hosts"), .url("https:///no-host"),
            .url("https://user@example.org"), .path("relative"), .bundleID("Example App"),
        ] {
            await expectCode(.invalidArgument) { try desktop.openTarget(target) }
        }
        await expectCode(.notFound) { try desktop.openTarget(.bundleID("com.example.Missing")) }
        #expect(opened.count == 3)
    }

    @Test func quartzBuildsEventsWithoutPosting() throws {
        let quartz = QuartzInput()
        let point = CGPoint(x: -10, y: 6)
        let wheel = try quartz.makeEvent(.scroll(x: -3, y: 4, at: point), flags: [])
        #expect(wheel.type == .scrollWheel && wheel.location == point)
        #expect(wheel.getIntegerValueField(.scrollWheelEventDeltaAxis1) == -4)
        #expect(wheel.getIntegerValueField(.scrollWheelEventDeltaAxis2) == 3)
        let click = try quartz.makeEvent(.button(.middle, down: true, at: point, count: 2), flags: .maskAlternate)
        #expect(click.type == .otherMouseDown && click.location == point)
        #expect(click.getIntegerValueField(.mouseEventClickState) == 2)
        #expect(click.flags.contains(.maskAlternate))
        let command = try quartz.makeEvent(.key(55, down: true), flags: .maskCommand)
        #expect(command.type == .flagsChanged && command.flags.contains(.maskCommand))
    }

    @Test func capabilitiesAndPermissionRejections() async throws {
        let f = Fixture()
        f.screen = false
        f.sink.allowed = false
        #expect(f.service.capabilities().captureFocusedScreen == .requiresPermission)
        #expect(f.service.capabilities().pointerFocusedScreen == .requiresPermission)
        #expect(f.service.capabilities().pressKeys == .requiresPermission)
        #expect(f.service.capabilities().clipboardPaste == .unsupported)
        #expect(f.service.capabilities().captureFocusedWindow == .requiresPermission)
        await expectCode(.permissionDenied) { try await f.capture() }
        await expectCode(.permissionDenied) { try await f.capture(.focusedWindow) }
        await expectCode(.permissionDenied) { try await f.act(.pressKeys(.with { $0.keys = ["a"] })) }
        #expect(f.sampled.isEmpty && f.windowSamples == 0 && f.sink.events.isEmpty)
        f.sink.allowed = true
        #expect(f.service.capabilities().pressKeys == .supported)
        #expect(f.service.capabilities().pointerFocusedScreen == .requiresPermission)
        f.screen = true
        #expect(f.service.capabilities().pointerFocusedScreen == .supported)
    }

    @Test func windowCaptureDoesNotRequireDisplayTrackingOrAccessibility() async throws {
        let f = Fixture(tracksDisplays: false)
        f.sink.allowed = false
        let capabilities = f.service.capabilities()
        #expect(capabilities.captureFocusedScreen == .unsupported)
        #expect(capabilities.captureFocusedWindow == .supported)
        #expect(capabilities.pointerFocusedWindow == .unsupported && capabilities.waitFocusedWindow == .unsupported)
        let capture = try await f.capture(.focusedWindow)
        let bitmap = try bitmap(top: f.top)
        #expect(capture.hasCapture && !capture.capture.captureID.isEmpty)
        #expect(capture.capture.width == bitmap.width && capture.capture.height == bitmap.height)
        #expect(capture.png == (try Screenshot.encodePNG(bitmap)))
        #expect(f.windowSamples == 1 && f.sampled.isEmpty && f.sink.events.isEmpty)
    }

    @Test func windowCaptureIDCannotDriveDisplayInputOrWaits() async throws {
        let f = Fixture()
        let display = try await f.capture().capture.captureID
        let window = try await f.capture(.focusedWindow).capture.captureID
        await expectCode(.unimplemented) {
            try await f.act(.movePointer(.with { $0.captureID = window; $0.point = .init() }))
        }
        await expectCode(.unimplemented) {
            try await f.service.waitForChange(waitRequest(window))
        }
        #expect(f.windowSamples == 1 && f.sampled == [1] && f.sink.events.isEmpty)
        let move = try await f.act(.movePointer(.with { $0.captureID = display; $0.point = .init() }))
        #expect(move.outcome == .dispatched)
        f.top = 255
        let wait = try await f.service.waitForChange(waitRequest(display, threshold: 50))
        #expect(wait.outcome == .changed)
    }

    @Test func windowCaptureReportsPermissionLossDuringFailedSample() async {
        let f = Fixture()
        f.revokeScreenOnWindowSample = true
        await expectCode(.permissionDenied) { try await f.capture(.focusedWindow) }
        #expect(f.windowSamples == 1)
    }

    @Test func waitUsesOriginalDisplayAndBaseline() async throws {
        let f = Fixture()
        let capture = try await f.capture()
        #expect(capture.png.prefix(8) == Data([137, 80, 78, 71, 13, 10, 26, 10]))
        f.focus = 2
        f.top = 255
        let changed = try await f.service.waitForChange(waitRequest(capture.capture.captureID, threshold: 50))
        #expect(changed.outcome == .changed && changed.changedPct == 50)
        #expect(changed.hasCapture && changed.capture.captureID != capture.capture.captureID)
        #expect(f.sampled == [1, 1])
        var invalid = waitRequest(capture.capture.captureID)
        invalid.minChangedPct = .infinity
        await expectCode(.invalidArgument) { try await f.service.waitForChange(invalid) }
        f.generation += 1
        let stale = try await f.service.waitForChange(waitRequest(capture.capture.captureID))
        #expect(stale.outcome == .targetUnavailable && !stale.hasChangedPct)
        await expectCode(.failedPrecondition) {
            try await f.act(.movePointer(.with { $0.captureID = capture.capture.captureID; $0.point = .init() }))
        }
        #expect(f.sink.events.isEmpty && f.sampled == [1, 1])
    }

    @Test func waitTimesOutAndDoesNotBlockInput() async throws {
        let f = Fixture()
        let capture = try await f.capture()
        let noChange = try await f.service.waitForChange(waitRequest(capture.capture.captureID, timeout: 250))
        #expect(noChange.outcome == .timedOut && noChange.hasChangedPct && noChange.changedPct == 0)
        f.sampled.removeAll()
        f.sampleDelay = .seconds(5)
        let waiting = Task { try await f.service.waitForChange(waitRequest(capture.capture.captureID, timeout: 5_000)) }
        try await eventually { f.sampled == [1] }
        let input = try await f.act(.pressKeys(.with { $0.keys = ["a"] }))
        #expect(input.outcome == .dispatched)
        waiting.cancel()
        await #expect(throws: CancellationError.self) { try await waiting.value }
    }

    @Test func pointerActionsUseFrameAndRespectHoldOwnership() async throws {
        let f = Fixture()
        let id = try await f.capture().capture.captureID
        let p = ComputerUse_V1_Point.with { $0.y = 1 }
        let location = CGPoint(x: -0.5, y: 1.5)
        let origin = CGPoint(x: -0.5, y: 0.5)
        let down = try await f.act(.pointerDown(.with {
            $0.captureID = id; $0.point = p; $0.button = .right; $0.modifiers = [.alt]
        }))
        let move = ComputerUse_V1_MovePointerAction.with { $0.captureID = id; $0.point = .init() }
        await expectCode(.failedPrecondition) { try await f.act(.movePointer(move), owner: 2) }
        _ = try await f.act(.movePointer(move))
        await expectCode(.failedPrecondition) { try await f.act(.releaseHold(.with { $0.holdID = down.holdID }), owner: 2) }
        _ = try await f.act(.releaseAll(.init()), owner: 2)
        _ = try await f.act(.releaseHold(.with { $0.holdID = down.holdID }))
        #expect(f.sink.events.map(\.event) == [
            .key(58, down: true), .movement(location, nil), .button(.right, down: true, at: location, count: 1),
            .movement(origin, .right), .button(.right, down: false, at: origin, count: 1), .key(58, down: false),
        ])
        f.sink.events.removeAll()
        _ = try await f.act(.scroll(.with { $0.captureID = id; $0.point = p; $0.deltaX = -3; $0.deltaY = 4 }))
        _ = try await f.act(.click(.with { $0.captureID = id; $0.point = p; $0.button = .middle; $0.count = 2 }))
        #expect(f.sink.events.map(\.event) == [
            .movement(location, nil), .scroll(x: -3, y: 4, at: location), .movement(location, nil),
            .button(.middle, down: true, at: location, count: 1), .button(.middle, down: false, at: location, count: 1),
            .button(.middle, down: true, at: location, count: 2), .button(.middle, down: false, at: location, count: 2),
        ])
    }

    @Test func dragPrevalidatesAndReleasesOnReconfiguration() async throws {
        let f = Fixture()
        let id = try await f.capture().capture.captureID
        let drag = ComputerUse_V1_DragAction.with {
            $0.captureID = id; $0.start = .init(); $0.end = .with { $0.y = 1 }; $0.durationMs = 400
        }
        var invalid = drag
        invalid.waypoints = [.with { $0.x = 1 }]
        await expectCode(.invalidArgument) { try await f.act(.drag(invalid)) }
        #expect(f.sink.events.isEmpty)
        let task = Task { try await f.act(.drag(drag)) }
        try await eventually { f.sink.events.count >= 2 }
        f.generation += 1
        #expect(try await task.value.outcome == .partial)
        guard case .button(.left, down: false, at: _, count: 1) = f.sink.events.last?.event else {
            Issue.record("Expected a button-up after the layout change")
            return
        }
    }

    @Test func chordPreservesExistingModifierAndTextIsLiteral() async throws {
        let f = Fixture()
        let hold = try await f.act(.keyDown(.with { $0.key = "Meta" }))
        _ = try await f.act(.pressKeys(.with { $0.keys = ["Meta", "a"] }))
        _ = try await f.act(.releaseHold(.with { $0.holdID = hold.holdID }))
        #expect(f.sink.events.map(\.event) == [.key(55, down: true), .key(0, down: true), .key(0, down: false), .key(55, down: false)])
        #expect(f.sink.events[2].flags.contains(.maskCommand))
        #expect(!f.sink.events[3].flags.contains(.maskCommand))
        f.sink.events.removeAll()
        let text = "Accént 👩‍💻\n" + String(repeating: "🙂", count: 20)
        _ = try await f.act(.typeText(.with { $0.text = text }))
        let inserted = f.sink.events.flatMap {
            if case .text(let data, down: true) = $0.event { return data }
            return [UInt16]()
        }
        #expect(inserted == Array(text.utf16))
        #expect(f.sink.events.allSatisfy { if case .text = $0.event { true } else { false } })
    }

    @Test func expiryCancellationFailureAndShutdownReleaseInputs() async throws {
        let f = Fixture()
        let hold = try await f.act(.keyDown(.with { $0.key = "a"; $0.timeoutMs = 30 }))
        let chord = Task { try await f.act(.pressKeys(.with { $0.keys = ["b"]; $0.durationMs = 700 })) }
        try await eventually { f.sink.events.contains { $0.event == .key(0, down: false) } }
        await expectCode(.failedPrecondition) { try await f.act(.releaseHold(.with { $0.holdID = hold.holdID })) }
        chord.cancel()
        #expect(try await chord.value.outcome == .partial)
        #expect(f.sink.events.last?.event == .key(11, down: false))
        f.sink.failOn = .key(11, down: true)
        let partial = try await f.act(.pressKeys(.with { $0.keys = ["Meta", "b"] }))
        #expect(partial.outcome == .partial)
        #expect(f.sink.events.last?.event == .key(55, down: false))
        f.sink.failOn = nil
        _ = try await f.act(.keyDown(.with { $0.key = "a" }))
        let active = Task { try await f.act(.pressKeys(.with { $0.keys = ["Meta", "b"]; $0.durationMs = 3_000 })) }
        try await eventually { f.sink.events.last?.event == .key(11, down: true) }
        f.service.shutdown()
        #expect(try await active.value.outcome == .partial)
        #expect(f.sink.events.suffix(3).map(\.event) == [.key(11, down: false), .key(55, down: false), .key(0, down: false)])
        await expectCode(.unavailable) { try await f.act(.pressKeys(.with { $0.keys = ["a"] })) }
    }

    @Test func failedHoldReleaseRetainsOwnership() async throws {
        let f = Fixture()
        let hold = try await f.act(.keyDown(.with { $0.key = "a" }))
        let release = ComputerUse_V1_PerformActionRequest.OneOf_Action.releaseHold(.with { $0.holdID = hold.holdID })
        f.sink.failOn = .key(0, down: false)
        #expect(try await f.act(release).outcome == .indeterminate)
        await expectCode(.failedPrecondition) { try await f.act(release, owner: 2) }
        f.sink.failOn = nil
        #expect(try await f.act(release).outcome == .dispatched)
        #expect(f.sink.events.map(\.event) == [.key(0, down: true), .key(0, down: false)])
    }
}

private func fixtureGeometry(generation: UInt64 = 0) -> CaptureGeometry {
    let display = DisplayGeometry(id: 1, bounds: CGRect(x: -1, y: 0, width: 1, height: 2),
                                  rotation: 0, pixelWidth: 1, pixelHeight: 2)
    let other = DisplayGeometry(id: 2, bounds: CGRect(x: 0, y: 0, width: 1, height: 2),
                                rotation: 0, pixelWidth: 2, pixelHeight: 4)
    return CaptureGeometry(layout: DisplayLayout(generation: generation, displays: [display, other]),
                           display: display, width: 1, height: 2)
}

private func bitmap(top: UInt8) throws -> CGImage {
    let data = Data([top, 0, 0, 255, 0, 0, 0, 255])
    let provider = try #require(CGDataProvider(data: data as CFData))
    let space = try #require(CGColorSpace(name: CGColorSpace.sRGB))
    return try #require(CGImage(width: 1, height: 2, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: 4,
                               space: space, bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                               provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent))
}

private func waitRequest(_ id: String, threshold: Double = 100, timeout: UInt32 = 1_000) -> ComputerUse_V1_WaitForChangeRequest {
    .with {
        $0.baselineCaptureID = id
        $0.region = .with { $0.width = 1; $0.height = 2 }
        $0.minChangedPct = threshold
        $0.timeoutMs = timeout
    }
}

@MainActor
private func expectCode<T>(_ code: RPCError.Code, _ operation: () async throws -> T) async {
    do {
        _ = try await operation()
        Issue.record("Expected \(code)")
    } catch let error as RPCError {
        #expect(error.code == code)
    } catch {
        Issue.record("Expected \(code), got \(error)")
    }
}

@MainActor
private func eventually(_ condition: () -> Bool) async throws {
    let deadline = ContinuousClock.now + .seconds(2)
    while !condition(), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(1)) }
    try #require(condition())
}

@MainActor
private final class FakeSink: DesktopEventSink {
    var allowed = true
    var position: CGPoint?
    var events: [(event: DesktopEvent, flags: CGEventFlags)] = []
    var failOn: DesktopEvent?

    func post(_ event: DesktopEvent, flags: CGEventFlags) throws {
        if event == failOn { throw RPCError(code: .internalError, message: "Fixture event failed") }
        events.append((event, flags))
        if case .movement(let point, _) = event { position = point }
    }
}

@MainActor
private final class Fixture {
    let sink = FakeSink()
    var screen = true
    var generation: UInt64 = 0
    var focus: CGDirectDisplayID = 1
    var top: UInt8 = 0
    var sampled: [CGDirectDisplayID] = []
    var windowSamples = 0
    var revokeScreenOnWindowSample = false
    var sampleDelay: Duration?

    private(set) var service: DesktopInteraction!

    init(tracksDisplays: Bool = true) {
        service = DesktopInteraction(
            screenAllowed: { [unowned self] in self.screen },
            layout: { [unowned self] in fixtureGeometry(generation: self.generation).layout },
            focusedDisplay: { [unowned self] _ in self.focus },
            image: { [unowned self] id in
                self.sampled.append(id)
                if let delay = self.sampleDelay { try await Task.sleep(for: delay) }
                return try bitmap(top: self.top)
            },
            windowImage: { [unowned self] in
                self.windowSamples += 1
                if self.revokeScreenOnWindowSample {
                    self.screen = false
                    throw RPCError(code: .internalError, message: "Fixture window capture failed")
                }
                return try bitmap(top: self.top)
            },
            input: InteractionInput(sink: sink) { name in
                switch name {
                case "a": return DesktopKey(code: 0)
                case "b": return DesktopKey(code: 11)
                case "Meta": return DesktopKey(code: 55, modifier: .command)
                default: throw InteractionValidation.invalid("Unsupported fixture key")
                }
            },
            tracksDisplays: tracksDisplays
        )
    }

    func capture(_ target: ComputerUse_V1_ScreenshotTarget = .focusedScreen) async throws -> ComputerUse_V1_CaptureResponse {
        try await service.capture(.with { $0.target = target })
    }

    func act(_ action: ComputerUse_V1_PerformActionRequest.OneOf_Action, owner: UInt8 = 1) async throws -> ComputerUse_V1_PerformActionResponse {
        try await service.performAction(.with { $0.ownerToken = Data(repeating: owner, count: 32); $0.action = action })
    }
}
