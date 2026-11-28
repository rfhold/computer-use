import Foundation
import GRPCCore

typealias ShortcutResponse = ComputerUse_V1_WatchShortcutResponse

struct ShortcutChord: Hashable {
    private static let modifiers = ["Ctrl", "Alt", "Shift", "Super"]
    private static let named: Set<String> = [
        "Space", "Enter", "Escape", "Tab", "Backspace", "Delete", "Insert", "Home", "End",
        "PageUp", "PageDown", "Left", "Right", "Up", "Down", "Help", "NumpadClear", "NumpadEnter", "Eisu", "Kana",
    ]
    static let typingKeys: Set<String> = [
        "`", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/",
        "Numpad0", "Numpad1", "Numpad2", "Numpad3", "Numpad4", "Numpad5",
        "Numpad6", "Numpad7", "Numpad8", "Numpad9", "NumpadDecimal", "NumpadMultiply",
        "NumpadAdd", "NumpadDivide", "NumpadSubtract", "NumpadEqual", "NumpadComma",
        "ISOSection", "JISYen", "JISUnderscore",
    ]
    private static let functionKeys = Set((1...24).map { "F\($0)" })

    let modifiers: [String]
    let trigger: String

    init(_ request: ComputerUse_V1_WatchShortcutRequest) throws {
        let canonical = Self.modifiers.filter { request.chord.contains($0) }
        let trigger = request.trigger
        let ascii = trigger.utf8.first ?? 0
        let alphanumeric = trigger.utf8.count == 1 && ((65...90).contains(ascii) || (48...57).contains(ascii))
        guard request.chord == canonical,
              request.keyDown || request.keyUp,
              ((alphanumeric || Self.typingKeys.contains(trigger)) && !canonical.isEmpty)
                  || Self.named.contains(trigger) || Self.functionKeys.contains(trigger)
        else {
            throw RPCError(code: .invalidArgument, message: "Expected a canonical shortcut and at least one edge")
        }
        self.modifiers = canonical
        self.trigger = trigger
    }

    var label: String {
        let names = ["Ctrl": "Control", "Alt": "Option", "Super": "Command"]
        return (modifiers.map { names[$0] ?? $0 } + [trigger]).joined(separator: "+")
    }
}

@MainActor
protocol ShortcutRegistrar: AnyObject {
    var onEdge: ((UInt32, Bool) -> Void)? { get set }
    func register(_ chord: ShortcutChord, id: UInt32) throws
    func unregister(id: UInt32)
    func shutdown()
}

@MainActor
final class ShortcutWatch {
    let id = UUID()
    let chord: ShortcutChord
    let updates: AsyncStream<Void>
    let endings: AsyncStream<RPCError>
    private let signal: AsyncStream<Void>.Continuation
    private let ending: AsyncStream<RPCError>.Continuation
    private let keyDown: Bool
    private let keyUp: Bool
    private var sawDown = false
    private var pending: [ShortcutResponse] = []
    private var failure: RPCError?

    init(chord: ShortcutChord, keyDown: Bool, keyUp: Bool) {
        self.chord = chord
        self.keyDown = keyDown
        self.keyUp = keyUp
        (updates, signal) = AsyncStream.makeStream(bufferingPolicy: .bufferingNewest(1))
        (endings, ending) = AsyncStream.makeStream(bufferingPolicy: .bufferingNewest(1))
    }

    func wantsEdge(down: Bool) -> Bool {
        if down {
            sawDown = true
            return keyDown
        }
        let paired = sawDown
        sawDown = false
        return paired && keyUp
    }

    func enqueue(_ event: ShortcutResponse) -> Bool {
        guard pending.count < 32 else { return false }
        pending.append(event)
        signal.yield()
        return true
    }

    func pop() throws -> ShortcutResponse? {
        if let failure { throw failure }
        return pending.isEmpty ? nil : pending.removeFirst()
    }

    func finish(_ error: RPCError?) {
        pending.removeAll()
        failure = error
        if let error { ending.yield(error) }
        ending.finish()
        signal.yield()
        signal.finish()
    }
}

@MainActor
final class ShortcutRegistry {
    private final class Registration {
        let id: UInt32
        var down = false
        var watches: [UUID: ShortcutWatch] = [:]

        init(id: UInt32) { self.id = id }
    }

    private let registrar: (any ShortcutRegistrar)?
    private let clock: () -> Date
    private let timestamp = ISO8601DateFormatter()
    private var byChord: [ShortcutChord: Registration] = [:]
    private var byID: [UInt32: ShortcutChord] = [:]
    private var watchCount = 0
    private var generation: UInt32 = 0
    private var stopped = false

    init(registrar: (any ShortcutRegistrar)?, clock: @escaping () -> Date = Date.init) {
        self.registrar = registrar
        self.clock = clock
        timestamp.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        registrar?.onEdge = { [weak self] id, down in self?.edge(id: id, down: down) }
    }

    func watch(_ request: ComputerUse_V1_WatchShortcutRequest) throws -> ShortcutWatch {
        try Task.checkCancellation()
        let chord = try ShortcutChord(request)
        guard !stopped else { throw RPCError(code: .unavailable, message: "Shortcut backend stopped") }
        guard let registrar else {
            throw RPCError(code: .unimplemented, message: "Global shortcuts require the Computer Use menu bar app")
        }
        guard watchCount < 256 else { throw Self.limit }
        let registration: Registration
        if let current = byChord[chord] {
            registration = current
        } else {
            guard byChord.count < 64, generation < UInt32.max else { throw Self.limit }
            generation += 1
            try registrar.register(chord, id: generation)
            registration = Registration(id: generation)
            byChord[chord] = registration
            byID[generation] = chord
        }
        let watch = ShortcutWatch(chord: chord, keyDown: request.keyDown, keyUp: request.keyUp)
        registration.watches[watch.id] = watch
        watchCount += 1
        _ = watch.enqueue(event(registration.id, .ready(.with { $0.effectiveTrigger = chord.label })))
        return watch
    }

    func remove(_ watch: ShortcutWatch, error: RPCError? = nil) {
        guard let registration = byChord[watch.chord],
              registration.watches.removeValue(forKey: watch.id) != nil else { return }
        watchCount -= 1
        watch.finish(error)
        if registration.watches.isEmpty {
            byChord.removeValue(forKey: watch.chord)
            byID.removeValue(forKey: registration.id)
            registrar?.unregister(id: registration.id)
        }
    }

    func shutdown() {
        guard !stopped else { return }
        stopped = true
        let error = RPCError(code: .unavailable, message: "Shortcut backend stopped")
        for registration in byChord.values {
            for watch in registration.watches.values { watch.finish(error) }
        }
        byChord.removeAll()
        byID.removeAll()
        watchCount = 0
        registrar?.shutdown()
    }

    private func edge(id: UInt32, down: Bool) {
        guard let chord = byID[id], let registration = byChord[chord], registration.down != down else { return }
        registration.down = down
        let update = event(id, .edge(down ? .down : .up))
        var overflow: [ShortcutWatch] = []
        for watch in registration.watches.values where watch.wantsEdge(down: down) {
            if !watch.enqueue(update) { overflow.append(watch) }
        }
        for watch in overflow {
            remove(watch, error: RPCError(code: .resourceExhausted, message: "shortcut watch overflow"))
        }
    }

    private func event(_ id: UInt32, _ value: ShortcutResponse.OneOf_Event) -> ShortcutResponse {
        .with {
            $0.generation = UInt64(id)
            $0.timestamp = timestamp.string(from: clock())
            $0.event = value
        }
    }

    private static let limit = RPCError(code: .resourceExhausted, message: "Native shortcut watch limit reached")
}
