import Carbon
import Foundation
import GRPCCore

struct ShortcutService: ComputerUse_V1_ShortcutService.SimpleServiceProtocol {
    let registry: ShortcutRegistry

    func watchShortcut(
        request: ComputerUse_V1_WatchShortcutRequest,
        response: RPCWriter<ShortcutResponse>,
        context: ServerContext
    ) async throws {
        guard !context.cancellation.isCancelled else { throw CancellationError() }
        let watch = try await registry.watch(request)
        do {
            try await withRPCCancellationHandler {
                guard !context.cancellation.isCancelled else { throw CancellationError() }
                try await Self.deliver(watch) { event in
                    guard !context.cancellation.isCancelled else { throw CancellationError() }
                    try await response.write(event)
                }
            } onCancelRPC: {
                Task { @MainActor in registry.remove(watch) }
            }
        } catch {
            await registry.remove(watch)
            throw error
        }
        await registry.remove(watch)
    }

    static func deliver(
        _ watch: ShortcutWatch,
        write: @escaping @Sendable (ShortcutResponse) async throws -> Void
    ) async throws {
        try await withThrowingTaskGroup(of: Void.self) { group in
            group.addTask {
                for await _ in watch.updates {
                    while let event = try await watch.pop() {
                        try Task.checkCancellation()
                        try await write(event)
                    }
                }
            }
            group.addTask {
                for await error in watch.endings { throw error }
            }
            defer { group.cancelAll() }
            try await group.next()
        }
    }
}

@MainActor
final class CarbonShortcutRegistrar: ShortcutRegistrar {
    var onEdge: ((UInt32, Bool) -> Void)?
    private var handler: EventHandlerRef?
    private var refs: [UInt32: EventHotKeyRef] = [:]
    private static let signature: OSType = 0x43555345

    func register(_ chord: ShortcutChord, id: UInt32) throws {
        guard let key = Self.keys[chord.trigger] else {
            throw RPCError(code: .failedPrecondition, message: "Shortcut trigger is not supported on macOS")
        }
        try installHandler()
        let mask = chord.modifiers.reduce(UInt32(0)) { $0 | Self.modifierMasks[$1, default: 0] }
        let hotKey = EventHotKeyID(signature: Self.signature, id: id)
        var ref: EventHotKeyRef?
        // Do not claim exclusive ownership from other apps.
        let status = RegisterEventHotKey(key, mask, hotKey, GetApplicationEventTarget(), 0, &ref)
        guard status == noErr, let ref else {
            throw RPCError(code: .failedPrecondition, message: "macOS declined the shortcut registration")
        }
        refs[id] = ref
    }

    func unregister(id: UInt32) {
        if let ref = refs[id], UnregisterEventHotKey(ref) == noErr {
            refs.removeValue(forKey: id)
        }
    }

    func shutdown() {
        for id in Array(refs.keys) { unregister(id: id) }
        if let handler {
            RemoveEventHandler(handler)
            self.handler = nil
        }
        onEdge = nil
    }

    private func installHandler() throws {
        guard handler == nil else { return }
        var types = [
            EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed)),
            EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyReleased)),
        ]
        let status = InstallEventHandler(GetApplicationEventTarget(), { _, event, context in
            guard let event, let context, Thread.isMainThread else { return OSStatus(eventNotHandledErr) }
            return MainActor.assumeIsolated {
                let owner = Unmanaged<CarbonShortcutRegistrar>.fromOpaque(context).takeUnretainedValue()
                return owner.receive(event)
            }
        }, types.count, &types, Unmanaged.passUnretained(self).toOpaque(), &handler)
        guard status == noErr else {
            throw RPCError(code: .unavailable, message: "Could not install the macOS shortcut handler")
        }
    }

    private func receive(_ event: EventRef) -> OSStatus {
        var hotKey = EventHotKeyID()
        let status = GetEventParameter(event, OSType(kEventParamDirectObject), OSType(typeEventHotKeyID),
                                       nil, MemoryLayout<EventHotKeyID>.size, nil, &hotKey)
        guard status == noErr, hotKey.signature == Self.signature, refs[hotKey.id] != nil else {
            return OSStatus(eventNotHandledErr)
        }
        onEdge?(hotKey.id, GetEventKind(event) == UInt32(kEventHotKeyPressed))
        return noErr
    }

    private static let modifierMasks: [String: UInt32] = [
        "Ctrl": UInt32(controlKey), "Alt": UInt32(optionKey), "Shift": UInt32(shiftKey), "Super": UInt32(cmdKey),
    ]

    static let keys: [String: UInt32] = [
        "A": UInt32(kVK_ANSI_A), "B": UInt32(kVK_ANSI_B), "C": UInt32(kVK_ANSI_C), "D": UInt32(kVK_ANSI_D),
        "E": UInt32(kVK_ANSI_E), "F": UInt32(kVK_ANSI_F), "G": UInt32(kVK_ANSI_G), "H": UInt32(kVK_ANSI_H),
        "I": UInt32(kVK_ANSI_I), "J": UInt32(kVK_ANSI_J), "K": UInt32(kVK_ANSI_K), "L": UInt32(kVK_ANSI_L),
        "M": UInt32(kVK_ANSI_M), "N": UInt32(kVK_ANSI_N), "O": UInt32(kVK_ANSI_O), "P": UInt32(kVK_ANSI_P),
        "Q": UInt32(kVK_ANSI_Q), "R": UInt32(kVK_ANSI_R), "S": UInt32(kVK_ANSI_S), "T": UInt32(kVK_ANSI_T),
        "U": UInt32(kVK_ANSI_U), "V": UInt32(kVK_ANSI_V), "W": UInt32(kVK_ANSI_W), "X": UInt32(kVK_ANSI_X),
        "Y": UInt32(kVK_ANSI_Y), "Z": UInt32(kVK_ANSI_Z),
        "0": UInt32(kVK_ANSI_0), "1": UInt32(kVK_ANSI_1), "2": UInt32(kVK_ANSI_2), "3": UInt32(kVK_ANSI_3),
        "4": UInt32(kVK_ANSI_4), "5": UInt32(kVK_ANSI_5), "6": UInt32(kVK_ANSI_6), "7": UInt32(kVK_ANSI_7),
        "8": UInt32(kVK_ANSI_8), "9": UInt32(kVK_ANSI_9),
        "F1": UInt32(kVK_F1), "F2": UInt32(kVK_F2), "F3": UInt32(kVK_F3), "F4": UInt32(kVK_F4),
        "F5": UInt32(kVK_F5), "F6": UInt32(kVK_F6), "F7": UInt32(kVK_F7), "F8": UInt32(kVK_F8),
        "F9": UInt32(kVK_F9), "F10": UInt32(kVK_F10), "F11": UInt32(kVK_F11), "F12": UInt32(kVK_F12),
        "F13": UInt32(kVK_F13), "F14": UInt32(kVK_F14), "F15": UInt32(kVK_F15), "F16": UInt32(kVK_F16),
        "F17": UInt32(kVK_F17), "F18": UInt32(kVK_F18), "F19": UInt32(kVK_F19), "F20": UInt32(kVK_F20),
        "Space": UInt32(kVK_Space), "Enter": UInt32(kVK_Return), "Escape": UInt32(kVK_Escape), "Tab": UInt32(kVK_Tab),
        "Backspace": UInt32(kVK_Delete), "Delete": UInt32(kVK_ForwardDelete), "Home": UInt32(kVK_Home),
        "End": UInt32(kVK_End), "PageUp": UInt32(kVK_PageUp), "PageDown": UInt32(kVK_PageDown),
        "Left": UInt32(kVK_LeftArrow), "Right": UInt32(kVK_RightArrow), "Up": UInt32(kVK_UpArrow),
        "Down": UInt32(kVK_DownArrow),
        "`": UInt32(kVK_ANSI_Grave), "-": UInt32(kVK_ANSI_Minus), "=": UInt32(kVK_ANSI_Equal),
        "[": UInt32(kVK_ANSI_LeftBracket), "]": UInt32(kVK_ANSI_RightBracket), "\\": UInt32(kVK_ANSI_Backslash),
        ";": UInt32(kVK_ANSI_Semicolon), "'": UInt32(kVK_ANSI_Quote), ",": UInt32(kVK_ANSI_Comma),
        ".": UInt32(kVK_ANSI_Period), "/": UInt32(kVK_ANSI_Slash),
        "Numpad0": UInt32(kVK_ANSI_Keypad0), "Numpad1": UInt32(kVK_ANSI_Keypad1), "Numpad2": UInt32(kVK_ANSI_Keypad2),
        "Numpad3": UInt32(kVK_ANSI_Keypad3), "Numpad4": UInt32(kVK_ANSI_Keypad4), "Numpad5": UInt32(kVK_ANSI_Keypad5),
        "Numpad6": UInt32(kVK_ANSI_Keypad6), "Numpad7": UInt32(kVK_ANSI_Keypad7), "Numpad8": UInt32(kVK_ANSI_Keypad8),
        "Numpad9": UInt32(kVK_ANSI_Keypad9), "NumpadDecimal": UInt32(kVK_ANSI_KeypadDecimal),
        "NumpadMultiply": UInt32(kVK_ANSI_KeypadMultiply), "NumpadAdd": UInt32(kVK_ANSI_KeypadPlus),
        "NumpadDivide": UInt32(kVK_ANSI_KeypadDivide), "NumpadSubtract": UInt32(kVK_ANSI_KeypadMinus),
        "NumpadEqual": UInt32(kVK_ANSI_KeypadEquals), "NumpadClear": UInt32(kVK_ANSI_KeypadClear),
        "NumpadEnter": UInt32(kVK_ANSI_KeypadEnter), "NumpadComma": UInt32(kVK_JIS_KeypadComma),
        "ISOSection": UInt32(kVK_ISO_Section), "JISYen": UInt32(kVK_JIS_Yen), "JISUnderscore": UInt32(kVK_JIS_Underscore),
        "Eisu": UInt32(kVK_JIS_Eisu), "Kana": UInt32(kVK_JIS_Kana), "Help": UInt32(kVK_Help),
    ]
}
