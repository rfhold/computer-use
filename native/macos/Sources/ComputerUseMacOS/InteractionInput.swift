import CoreGraphics
import Foundation
import GRPCCore

@MainActor
final class InteractionInput {
    private enum Press {
        case modifier(DesktopModifier)
        case key(CGKeyCode)
        case button(DesktopButton, at: CGPoint, count: Int)
        case text([UInt16])
    }

    private final class Sequence {
        var sent = 0
        var pressed: [Press] = []
    }

    private struct Hold {
        let owner: Data
        let sequence: Sequence
        let expiry: Task<Void, Never>
    }

    private let sink: any DesktopEventSink
    private let clock: InteractionClock
    private let resolve: @MainActor (String) throws -> DesktopKey
    private var modifiers: [DesktopModifier: Int] = [:]
    private var keys: Set<CGKeyCode> = []
    private var pointer: (DesktopButton, Data)?
    private var holds: [String: Hold] = [:]
    private var incomplete: [Sequence] = []
    private var active: Sequence?
    private var activeTask: Task<ComputerUse_V1_PerformActionResponse, any Error>?
    private var queue: [(UUID, CheckedContinuation<Void, any Error>)] = []
    private var busy = false
    private var stopped = false

    init(
        sink: any DesktopEventSink = QuartzInput(), clock: InteractionClock = InteractionClock(),
        resolve: @escaping @MainActor (String) throws -> DesktopKey = QuartzInput.resolveKey
    ) {
        self.sink = sink
        self.clock = clock
        self.resolve = resolve
    }

    var isAllowed: Bool { sink.allowed }

    func perform(
        _ request: ComputerUse_V1_PerformActionRequest,
        preparePaste: (() throws -> Bool)? = nil,
        lookup: @escaping (String) throws -> CaptureGeometry,
        verify: @escaping (CaptureGeometry) throws -> Void
    ) async throws -> ComputerUse_V1_PerformActionResponse {
        let owner = request.ownerToken
        guard owner.count == 32, let action = request.action else {
            throw InteractionValidation.invalid("Expected a 32-byte owner token and an action")
        }
        try Task.checkCancellation()
        guard !stopped else { throw Self.stopping }
        switch action {
        case .releaseHold(let action):
            try InteractionValidation.id(action.holdID)
            guard let hold = holds[action.holdID], hold.owner == owner else {
                throw RPCError(code: .failedPrecondition, message: "Hold is unknown, expired, or belongs to another owner")
            }
            return receipt(releaseHold(action.holdID) ? .dispatched : .indeterminate)
        case .releaseAll:
            var complete = true
            for id in holds.keys.filter({ holds[$0]?.owner == owner }).sorted() {
                if !releaseHold(id) { complete = false }
            }
            return receipt(complete ? .dispatched : .indeterminate)
        default: break
        }

        try await acquire()
        defer { advance() }
        try Task.checkCancellation()
        guard !stopped else { throw Self.stopping }

        let task = Task {
            try await run(action, owner: owner, preparePaste: preparePaste, lookup: lookup, verify: verify)
        }
        activeTask = task
        defer { activeTask = nil }
        return try await withTaskCancellationHandler {
            try await task.value
        } onCancel: {
            task.cancel()
        }
    }

    private func acquire() async throws {
        if !busy {
            busy = true
            return
        }
        guard queue.count < 15 else { throw RPCError(code: .resourceExhausted, message: "Input queue is full") }
        let id = UUID()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, any Error>) in
                queue.append((id, continuation))
            }
        } onCancel: {
            Task { @MainActor in
                if let index = self.queue.firstIndex(where: { $0.0 == id }) {
                    self.queue.remove(at: index).1.resume(throwing: CancellationError())
                }
            }
        }
    }

    private func advance() {
        if queue.isEmpty { busy = false }
        else { queue.removeFirst().1.resume() }
    }

    private func run(
        _ action: ComputerUse_V1_PerformActionRequest.OneOf_Action, owner: Data,
        preparePaste: (() throws -> Bool)?,
        lookup: (String) throws -> CaptureGeometry, verify: (CaptureGeometry) throws -> Void
    ) async throws -> ComputerUse_V1_PerformActionResponse {
        try ready()
        guard incomplete.isEmpty else {
            throw RPCError(code: .failedPrecondition, message: "Could not clear prior input; stop and check the desktop")
        }
        let sequence = Sequence()
        active = sequence
        defer { active = nil }

        func point(_ value: ComputerUse_V1_Point, present: Bool, geometry: CaptureGeometry) throws -> CGPoint {
            guard present else { throw InteractionValidation.invalid("Expected an image point") }
            return try geometry.point(value)
        }

        do {
            switch action {
            case .movePointer(let a):
                let geometry = try lookup(a.captureID)
                let location = try point(a.point, present: a.hasPoint, geometry: geometry)
                if let pointer, pointer.1 != owner { throw conflict }
                try verify(geometry)
                try emit(.movement(location, pointer?.0), on: sequence)
            case .click(let a):
                let geometry = try lookup(a.captureID)
                let location = try point(a.point, present: a.hasPoint, geometry: geometry)
                let button = try button(a.button)
                let flags = try modifiers(a.modifiers)
                let count = a.hasCount ? a.count : 1
                guard (1...10).contains(count) else { throw InteractionValidation.invalid("Expected 1 to 10 clicks") }
                guard pointer == nil else { throw conflict }
                try verify(geometry)
                for modifier in flags { try press(.modifier(modifier), owner: owner, on: sequence) }
                try verify(geometry)
                try emit(.movement(location, nil), on: sequence)
                for n in 1...Int(count) {
                    try verify(geometry)
                    try press(.button(button, at: location, count: n), owner: owner, on: sequence)
                    try liftLast(sequence, at: location)
                }
            case .drag(let a):
                let geometry = try lookup(a.captureID)
                let start = try point(a.start, present: a.hasStart, geometry: geometry)
                let end = try point(a.end, present: a.hasEnd, geometry: geometry)
                guard a.waypoints.count <= 64 else { throw InteractionValidation.invalid("Expected at most 64 waypoints") }
                let path = [start] + (try a.waypoints.map(geometry.point)) + [end]
                let duration = try duration(a.hasDurationMs ? a.durationMs : nil, default: 250)
                guard pointer == nil else { throw conflict }
                try verify(geometry)
                try emit(.movement(start, nil), on: sequence)
                try press(.button(.left, at: start, count: 1), owner: owner, on: sequence)
                let began = clock.now()
                let segments = path.count - 1
                let steps = max(1, Int(duration) / (16 * segments))
                var last = start
                for i in 0..<segments {
                    for step in 1...steps {
                        let n = i * steps + step
                        if duration > 0 {
                            try await clock.sleepUntil(began + .milliseconds(Int(duration) * n / (segments * steps)))
                        }
                        try ready()
                        try verify(geometry)
                        let ratio = Double(step) / Double(steps)
                        let a = path[i], b = path[i + 1]
                        last = CGPoint(x: a.x + (b.x - a.x) * ratio, y: a.y + (b.y - a.y) * ratio)
                        try emit(.movement(last, .left), on: sequence)
                    }
                }
                try liftLast(sequence, at: last)
            case .scroll(let a):
                let geometry = try lookup(a.captureID)
                let location = try point(a.point, present: a.hasPoint, geometry: geometry)
                guard a.deltaX != 0 || a.deltaY != 0 else {
                    throw InteractionValidation.invalid("Expected nonzero scroll steps")
                }
                guard pointer == nil else { throw conflict }
                try verify(geometry)
                try emit(.movement(location, nil), on: sequence)
                let minimum = -Int32.max
                try emit(.scroll(x: max(minimum, a.deltaX), y: max(minimum, a.deltaY), at: location), on: sequence)
                if a.deltaX == .min || a.deltaY == .min {
                    try emit(.scroll(x: a.deltaX == .min ? -1 : 0, y: a.deltaY == .min ? -1 : 0, at: location), on: sequence)
                }
            case .pressKeys(let a):
                guard (1...16).contains(a.keys.count), Set(a.keys).count == a.keys.count else {
                    throw InteractionValidation.invalid("Expected 1 to 16 distinct keys")
                }
                let chord = try a.keys.map(key)
                guard Set(chord.map(\.code)).count == chord.count else {
                    throw InteractionValidation.invalid("Keys resolve to the same physical key")
                }
                let duration = try duration(a.hasDurationMs ? a.durationMs : nil, default: 0)
                try validateAvailable(chord)
                if let preparePaste {
                    guard modifiers.isEmpty, keys.isEmpty else { throw conflict }
                    try Task.checkCancellation()
                    do {
                        if try preparePaste() { sequence.sent += 1 }
                    } catch {
                        return receipt(.indeterminate)
                    }
                }
                for key in chord { try pressKey(key, owner: owner, on: sequence) }
                if duration > 0 { try await clock.sleepUntil(clock.now() + .milliseconds(duration)) }
            case .typeText(let a):
                guard (1...65_536).contains(a.text.utf8.count) else {
                    throw InteractionValidation.invalid("Expected text of 1 to 65536 UTF-8 bytes")
                }
                guard modifiers.isEmpty, keys.isEmpty else { throw conflict }
                var units: [UInt16] = []
                for scalar in a.text.unicodeScalars {
                    if units.count + scalar.utf16.count > 20 {
                        try press(.text(units), owner: owner, on: sequence)
                        try liftLast(sequence)
                        units.removeAll(keepingCapacity: true)
                        await Task.yield()
                    }
                    units.append(contentsOf: scalar.utf16)
                }
                if !units.isEmpty {
                    try press(.text(units), owner: owner, on: sequence)
                    try liftLast(sequence)
                }
            case .keyDown(let a):
                let timeout = try InteractionValidation.timeout(a.hasTimeoutMs ? a.timeoutMs : nil)
                let key = try key(a.key)
                try validateAvailable([key], holding: true)
                try pressKey(key, owner: owner, on: sequence)
                return makeHold(owner: owner, sequence: sequence, timeout: timeout)
            case .pointerDown(let a):
                let geometry = try lookup(a.captureID)
                let location = try point(a.point, present: a.hasPoint, geometry: geometry)
                let button = try button(a.button)
                let flags = try modifiers(a.modifiers)
                let timeout = try InteractionValidation.timeout(a.hasTimeoutMs ? a.timeoutMs : nil)
                guard pointer == nil else { throw conflict }
                guard holds.count < 64 else { throw RPCError(code: .resourceExhausted, message: "Too many active input holds") }
                try verify(geometry)
                for modifier in flags { try press(.modifier(modifier), owner: owner, on: sequence) }
                try verify(geometry)
                try emit(.movement(location, nil), on: sequence)
                try press(.button(button, at: location, count: 1), owner: owner, on: sequence)
                return makeHold(owner: owner, sequence: sequence, timeout: timeout)
            case .releaseHold, .releaseAll:
                preconditionFailure("Release actions bypass the input lane")
            }
            try Task.checkCancellation()
            return receipt(cleanup(sequence) ? .dispatched : .indeterminate)
        } catch {
            let sent = sequence.sent
            let clean = cleanup(sequence)
            guard sent > 0 || !clean else { throw error }
            return receipt(clean ? .partial : .indeterminate)
        }
    }

    private func ready() throws {
        try Task.checkCancellation()
        guard !stopped else { throw Self.stopping }
        guard sink.allowed else { throw RPCError(code: .permissionDenied, message: "Allow Accessibility access for Computer Use") }
    }

    private var flags: CGEventFlags {
        modifiers.keys.reduce(into: CGEventFlags()) { $0.formUnion($1.flags) }
    }

    private func emit(_ event: DesktopEvent, on sequence: Sequence) throws {
        try ready()
        try sink.post(event, flags: flags)
        sequence.sent += 1
    }

    private func press(_ press: Press, owner: Data, on sequence: Sequence) throws {
        switch press {
        case .modifier(let modifier):
            modifiers[modifier, default: 0] += 1
            if modifiers[modifier] == 1 {
                do { try emit(.key(modifier.code, down: true), on: sequence) }
                catch { modifiers.removeValue(forKey: modifier); throw error }
            }
        case .key(let code):
            try emit(.key(code, down: true), on: sequence)
            keys.insert(code)
        case .button(let button, let point, let count):
            try emit(.button(button, down: true, at: point, count: count), on: sequence)
            pointer = (button, owner)
        case .text(let utf16):
            try emit(.text(utf16, down: true), on: sequence)
        }
        sequence.pressed.append(press)
    }

    private func liftLast(_ sequence: Sequence, at point: CGPoint? = nil) throws {
        guard let item = sequence.pressed.last else { return }
        try lift(item, at: point)
        sequence.pressed.removeLast()
    }

    private func lift(_ item: Press, at point: CGPoint?) throws {
        switch item {
        case .modifier(let modifier):
            if let count = modifiers[modifier], count > 1 {
                modifiers[modifier] = count - 1
            } else if modifiers[modifier] != nil {
                try postRelease(.key(modifier.code, down: false), flags: flags.subtracting(modifier.flags))
                modifiers.removeValue(forKey: modifier)
            }
        case .key(let code):
            try postRelease(.key(code, down: false), flags: flags)
            keys.remove(code)
        case .button(let button, let start, let count):
            try postRelease(.button(button, down: false, at: point ?? sink.position ?? start, count: count), flags: flags)
            pointer = nil
        case .text(let utf16):
            try postRelease(.text(utf16, down: false), flags: flags)
        }
    }

    private func postRelease(_ event: DesktopEvent, flags: CGEventFlags) throws {
        let allowed = sink.allowed
        try sink.post(event, flags: flags)
        guard allowed else {
            throw RPCError(code: .permissionDenied, message: "Accessibility access was lost before input release")
        }
    }

    private func cleanup(_ sequence: Sequence, keepFailures: Bool = true) -> Bool {
        var failed: [Press] = []
        while let item = sequence.pressed.popLast() {
            do { try lift(item, at: nil) }
            catch { failed.append(item) }
        }
        sequence.pressed = failed.reversed()
        if !failed.isEmpty && keepFailures && !incomplete.contains(where: { $0 === sequence }) {
            incomplete.append(sequence)
        }
        return failed.isEmpty
    }

    private func reapIncomplete() {
        incomplete = incomplete.filter { !cleanup($0, keepFailures: false) }
    }

    private func makeHold(owner: Data, sequence: Sequence, timeout: UInt32) -> ComputerUse_V1_PerformActionResponse {
        let id = UUID().uuidString
        let end = clock.now() + .milliseconds(timeout)
        let expiry = Task { [weak self, clock] in
            do { try await clock.sleepUntil(end) } catch { return }
            guard !Task.isCancelled else { return }
            _ = self?.releaseHold(id, final: true)
        }
        holds[id] = Hold(owner: owner, sequence: sequence, expiry: expiry)
        var result = receipt(.dispatched)
        result.holdID = id
        return result
    }

    private func releaseHold(_ id: String, final: Bool = false) -> Bool {
        guard let hold = holds[id] else { return true }
        let clean = cleanup(hold.sequence, keepFailures: final)
        if clean || final {
            holds.removeValue(forKey: id)
            hold.expiry.cancel()
        }
        return clean
    }

    func shutdown() {
        guard !stopped else { return }
        stopped = true
        activeTask?.cancel()
        let queued = queue
        queue.removeAll()
        for (_, continuation) in queued { continuation.resume(throwing: Self.stopping) }
        if let active { _ = cleanup(active) }
        for id in Array(holds.keys) { _ = releaseHold(id, final: true) }
        reapIncomplete()
    }

    private func duration(_ value: UInt32?, default fallback: UInt32) throws -> UInt32 {
        let value = value ?? fallback
        guard value <= 60_000 else { throw InteractionValidation.invalid("Expected a duration of 0 to 60000 ms") }
        return value
    }

    private func key(_ name: String) throws -> DesktopKey {
        guard (1...64).contains(name.utf8.count) else { throw InteractionValidation.invalid("Expected a key of 1 to 64 UTF-8 bytes") }
        return try resolve(name)
    }

    private func validateAvailable(_ chord: [DesktopKey], holding: Bool = false) throws {
        for key in chord {
            if let modifier = key.modifier {
                if holding && modifiers[modifier] != nil { throw conflict }
            } else if keys.contains(key.code) {
                throw conflict
            }
        }
        if holding, holds.count >= 64 { throw RPCError(code: .resourceExhausted, message: "Too many active input holds") }
    }

    private func pressKey(_ key: DesktopKey, owner: Data, on sequence: Sequence) throws {
        for modifier in key.implicit { try press(.modifier(modifier), owner: owner, on: sequence) }
        if let modifier = key.modifier { try press(.modifier(modifier), owner: owner, on: sequence) }
        else { try press(.key(key.code), owner: owner, on: sequence) }
    }

    private func button(_ value: ComputerUse_V1_PointerButton) throws -> DesktopButton {
        switch value {
        case .unspecified, .left: .left
        case .middle: .middle
        case .right: .right
        default: throw InteractionValidation.invalid("Unknown pointer button")
        }
    }

    private func modifiers(_ values: [ComputerUse_V1_Modifier]) throws -> [DesktopModifier] {
        guard Set(values).count == values.count, values.count <= 4 else {
            throw InteractionValidation.invalid("Expected distinct modifiers")
        }
        return try values.map {
            switch $0 {
            case .shift: .shift
            case .control: .control
            case .alt: .option
            case .meta: .command
            default: throw InteractionValidation.invalid("Unknown modifier")
            }
        }
    }

    private func receipt(_ outcome: ComputerUse_V1_ActionOutcome) -> ComputerUse_V1_PerformActionResponse {
        var response = ComputerUse_V1_PerformActionResponse()
        response.outcome = outcome
        return response
    }

    private var conflict: RPCError {
        RPCError(code: .failedPrecondition, message: "Input conflicts with an active hold")
    }

    private static var stopping: RPCError {
        RPCError(code: .unavailable, message: "Desktop input is shutting down")
    }
}
