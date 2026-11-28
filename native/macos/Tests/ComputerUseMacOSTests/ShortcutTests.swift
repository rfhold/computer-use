import Foundation
import GRPCCore
import Testing
@testable import ComputerUseMacOS

@MainActor
struct ShortcutTests {
    @Test func extendedKeysHaveDistinctCarbonCodesAndProtectTyping() throws {
        let keys = CarbonShortcutRegistrar.keys
        #expect(Set(keys.values).count == keys.count)
        for trigger in ShortcutChord.typingKeys {
            #expect(keys[trigger] != nil)
            #expect(throws: RPCError.self) {
                try ShortcutChord(request(modifiers: [], trigger: trigger))
            }
            #expect(try ShortcutChord(request(trigger: trigger)).trigger == trigger)
        }
        for trigger in ["NumpadEnter", "NumpadClear", "Help", "Eisu", "Kana"] {
            #expect(keys[trigger] != nil)
            #expect(try ShortcutChord(request(modifiers: [], trigger: trigger)).trigger == trigger)
        }
        for trigger in ["MediaPlayPause", "Shift", "CapsLock", "Fn"] {
            #expect(throws: RPCError.self) { try ShortcutChord(request(trigger: trigger)) }
        }
    }

    @Test func clientsShareRegistrationAndChooseEdges() throws {
        let fake = FakeShortcutRegistrar()
        let registry = ShortcutRegistry(registrar: fake)
        let both = try registry.watch(request())
        let releaseOnly = try registry.watch(request(down: false))
        let other = try registry.watch(request(trigger: "T"))
        #expect(fake.registered == [1: "Control+Option+Space", 2: "Control+Option+T"])
        #expect(try both.pop()?.ready.effectiveTrigger == "Control+Option+Space")
        #expect(try releaseOnly.pop()?.generation == 1)
        #expect(try other.pop()?.generation == 2)

        fake.emit(1, false)
        fake.emit(1, true)
        fake.emit(1, true)
        #expect(try both.pop()?.edge == .down)
        #expect(try both.pop() == nil)
        #expect(try releaseOnly.pop() == nil)
        #expect(try other.pop() == nil)

        let joinedDuringHold = try registry.watch(request(down: false))
        #expect(try joinedDuringHold.pop()?.generation == 1)
        registry.remove(both)
        registry.remove(both)
        #expect(fake.unregistered.isEmpty)
        fake.emit(1, false)
        #expect(try releaseOnly.pop()?.edge == .up)
        #expect(try joinedDuringHold.pop() == nil)
        fake.emit(1, true)
        fake.emit(1, false)
        #expect(try joinedDuringHold.pop()?.edge == .up)

        registry.remove(releaseOnly)
        #expect(fake.unregistered.isEmpty)
        registry.remove(joinedDuringHold)
        #expect(fake.unregistered == [1])
        let replacement = try registry.watch(request())
        #expect(try replacement.pop()?.generation == 3)
        fake.emit(1, true)
        #expect(try replacement.pop() == nil)
        fake.emit(3, true)
        #expect(try replacement.pop()?.edge == .down)

        registry.shutdown()
        registry.shutdown()
        #expect(fake.registered.isEmpty && fake.shutdownCount == 1)
        #expect(throws: RPCError.self) { try other.pop() }
    }

    @Test func overflowTerminatesOnlyTheSlowWatcher() throws {
        let fake = FakeShortcutRegistrar()
        let registry = ShortcutRegistry(registrar: fake)
        defer { registry.shutdown() }
        let slow = try registry.watch(request())
        let fast = try registry.watch(request(up: false))
        #expect(try fast.pop()?.generation == 1)

        for _ in 0..<17 {
            fake.emit(1, true)
            #expect(try fast.pop()?.edge == .down)
            fake.emit(1, false)
            #expect(try fast.pop() == nil)
        }
        #expect(throws: RPCError.self) { try slow.pop() }
        do {
            _ = try slow.pop()
        } catch let error as RPCError {
            #expect(error.code == .resourceExhausted && error.message == "shortcut watch overflow")
        }
        #expect(fake.unregistered.isEmpty)
        registry.remove(fast)
        #expect(fake.unregistered == [1])
    }

    @Test func overflowInterruptsAWriterThatIsWaitingForTheClient() async throws {
        let fake = FakeShortcutRegistrar()
        let registry = ShortcutRegistry(registrar: fake)
        defer { registry.shutdown() }
        let watch = try registry.watch(request())
        let (entered, signal) = AsyncStream<Void>.makeStream(bufferingPolicy: .bufferingNewest(1))
        let delivery = Task {
            try await ShortcutService.deliver(watch) { _ in
                signal.yield()
                try await Task.sleep(for: .seconds(2))
                throw RPCError(code: .deadlineExceeded, message: "Fixture writer timed out")
            }
        }
        for await _ in entered { break }
        for _ in 0..<17 {
            fake.emit(1, true)
            fake.emit(1, false)
        }
        do {
            try await delivery.value
            Issue.record("Expected overflow to interrupt the blocked writer")
        } catch let error as RPCError {
            #expect(error.code == .resourceExhausted && error.message == "shortcut watch overflow")
        }
        #expect(fake.unregistered == [1])
    }

    @Test func invalidRequestsAndNativeFailuresDoNotLeakWatches() throws {
        let fake = FakeShortcutRegistrar()
        let registry = ShortcutRegistry(registrar: fake)
        defer { registry.shutdown() }
        #expect(throws: RPCError.self) { try registry.watch(request(down: false, up: false)) }
        #expect(throws: RPCError.self) { try registry.watch(request(modifiers: ["Alt", "Ctrl"])) }
        #expect(throws: RPCError.self) { try registry.watch(request(modifiers: ["Ctrl", "Ctrl"])) }
        #expect(throws: RPCError.self) { try registry.watch(request(modifiers: [], trigger: "T")) }
        #expect(fake.attempts == 0)
        fake.reject = true
        #expect(throws: RPCError.self) { try registry.watch(request()) }
        #expect(fake.attempts == 1 && fake.registered.isEmpty)
        fake.reject = false
        let watch = try registry.watch(request())
        #expect(try watch.pop()?.generation == 2)
        #expect(fake.attempts == 2)
        registry.remove(watch)
        #expect(fake.unregistered == [2])
    }

    @Test func backendWatchLimitAndLastWatcherCleanup() throws {
        let fake = FakeShortcutRegistrar()
        let registry = ShortcutRegistry(registrar: fake)
        defer { registry.shutdown() }
        let watches = try (0..<256).map { _ in try registry.watch(request()) }
        #expect(fake.attempts == 1)
        #expect(throws: RPCError.self) { try registry.watch(request()) }
        for watch in watches.dropLast() { registry.remove(watch) }
        #expect(fake.unregistered.isEmpty)
        registry.remove(try #require(watches.last))
        #expect(fake.unregistered == [1])
        registry.remove(try registry.watch(request()))
        #expect(fake.unregistered == [1, 2])
    }

    @Test func standaloneBackendDoesNotRegisterHotkeys() {
        let registry = ShortcutRegistry(registrar: nil)
        do {
            _ = try registry.watch(request())
            Issue.record("Expected standalone shortcut registration to be unsupported")
        } catch let error as RPCError {
            #expect(error.code == .unimplemented)
        } catch {
            Issue.record("Unexpected error: \(error)")
        }
    }
}

private func request(
    modifiers: [String] = ["Ctrl", "Alt"],
    trigger: String = "Space",
    down: Bool = true,
    up: Bool = true
) -> ComputerUse_V1_WatchShortcutRequest {
    .with {
        $0.chord = modifiers
        $0.trigger = trigger
        $0.keyDown = down
        $0.keyUp = up
    }
}

@MainActor
private final class FakeShortcutRegistrar: ShortcutRegistrar {
    var onEdge: ((UInt32, Bool) -> Void)?
    var registered: [UInt32: String] = [:]
    var unregistered: [UInt32] = []
    var attempts = 0
    var shutdownCount = 0
    var reject = false

    func register(_ chord: ShortcutChord, id: UInt32) throws {
        attempts += 1
        if reject { throw RPCError(code: .failedPrecondition, message: "fixture registration rejected") }
        registered[id] = chord.label
    }

    func unregister(id: UInt32) {
        unregistered.append(id)
        registered.removeValue(forKey: id)
    }

    func shutdown() {
        shutdownCount += 1
        registered.removeAll()
        onEdge = nil
    }

    func emit(_ id: UInt32, _ down: Bool) { onEdge?(id, down) }
}
