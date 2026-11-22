import Carbon
import CoreGraphics
import Foundation
import GRPCCore

enum DesktopModifier: CaseIterable, Hashable {
    case shift, control, option, command

    var code: CGKeyCode {
        switch self {
        case .shift: 56
        case .control: 59
        case .option: 58
        case .command: 55
        }
    }

    var flags: CGEventFlags {
        switch self {
        case .shift: .maskShift
        case .control: .maskControl
        case .option: .maskAlternate
        case .command: .maskCommand
        }
    }
}

enum DesktopButton: Hashable {
    case left, middle, right

    var quartz: CGMouseButton {
        switch self {
        case .left: .left
        case .middle: .center
        case .right: .right
        }
    }

    func event(down: Bool) -> CGEventType {
        switch (self, down) {
        case (.left, true): .leftMouseDown
        case (.left, false): .leftMouseUp
        case (.middle, true): .otherMouseDown
        case (.middle, false): .otherMouseUp
        case (.right, true): .rightMouseDown
        case (.right, false): .rightMouseUp
        }
    }

    var dragged: CGEventType {
        switch self {
        case .left: .leftMouseDragged
        case .middle: .otherMouseDragged
        case .right: .rightMouseDragged
        }
    }
}

struct DesktopKey {
    let code: CGKeyCode
    var modifier: DesktopModifier? = nil
    var implicit: [DesktopModifier] = []
}

enum DesktopEvent: Equatable {
    case movement(CGPoint, DesktopButton?)
    case button(DesktopButton, down: Bool, at: CGPoint, count: Int)
    case key(CGKeyCode, down: Bool)
    case text([UInt16], down: Bool)
    case scroll(x: Int32, y: Int32, at: CGPoint)
}

@MainActor
protocol DesktopEventSink {
    var allowed: Bool { get }
    var position: CGPoint? { get }
    func post(_ event: DesktopEvent, flags: CGEventFlags) throws
}

@MainActor
struct QuartzInput: DesktopEventSink {
    private let source = CGEventSource(stateID: .hidSystemState)

    var allowed: Bool { CGPreflightPostEventAccess() }
    var position: CGPoint? { CGEvent(source: source)?.location }

    func post(_ event: DesktopEvent, flags: CGEventFlags) throws {
        try makeEvent(event, flags: flags).post(tap: .cghidEventTap)
    }

    func makeEvent(_ event: DesktopEvent, flags: CGEventFlags) throws -> CGEvent {
        let output: CGEvent?
        switch event {
        case let .movement(point, button):
            output = CGEvent(mouseEventSource: source, mouseType: button?.dragged ?? .mouseMoved,
                             mouseCursorPosition: point, mouseButton: button?.quartz ?? .left)
        case let .button(button, down, point, count):
            output = CGEvent(mouseEventSource: source, mouseType: button.event(down: down),
                             mouseCursorPosition: point, mouseButton: button.quartz)
            output?.setIntegerValueField(.mouseEventClickState, value: Int64(count))
        case let .key(code, down):
            output = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: down)
            if DesktopModifier.allCases.contains(where: { $0.code == code }) {
                output?.type = .flagsChanged
            }
        case let .text(units, down):
            output = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down)
            units.withUnsafeBufferPointer {
                output?.keyboardSetUnicodeString(stringLength: $0.count, unicodeString: $0.baseAddress)
            }
        case let .scroll(x, y, point):
            output = CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 2,
                             wheel1: -y, wheel2: -x, wheel3: 0)
            output?.location = point
        }
        guard let output else { throw RPCError(code: .internalError, message: "Could not construct a Quartz event") }
        output.flags = flags
        return output
    }

    static func resolveKey(_ name: String) throws -> DesktopKey {
        if let modifier: DesktopModifier = switch name {
        case "Shift": .shift
        case "Control": .control
        case "Alt": .option
        case "Meta": .command
        default: nil
        } {
            return DesktopKey(code: modifier.code, modifier: modifier)
        }
        if let code = namedKeys[name] { return DesktopKey(code: code) }
        guard name.count == 1,
              let source = TISCopyCurrentKeyboardLayoutInputSource()?.takeRetainedValue(),
              let property = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) else {
            throw unsupportedKey
        }
        let data = Unmanaged<CFData>.fromOpaque(property).takeUnretainedValue()
        return try withExtendedLifetime((source, data)) {
            guard let bytes = CFDataGetBytePtr(data) else { throw unsupportedKey }
            let layout = UnsafeRawPointer(bytes).assumingMemoryBound(to: UCKeyboardLayout.self)
            let keyboardType = UInt32(LMGetKbdType())
            var characters = [UniChar](repeating: 0, count: 8)
            for (modifiers, state) in [
                ([], 0), ([DesktopModifier.shift], shiftKey), ([.option], optionKey), ([.shift, .option], shiftKey | optionKey),
            ] {
                for code: CGKeyCode in 0...127 {
                    var dead: UInt32 = 0
                    var length = 0
                    let status = UCKeyTranslate(
                        layout, code, UInt16(kUCKeyActionDown), UInt32(state >> 8), keyboardType,
                        OptionBits(kUCKeyTranslateNoDeadKeysMask), &dead, characters.count, &length, &characters
                    )
                    if status == noErr, dead == 0, length > 0,
                       String(decoding: characters.prefix(length), as: UTF16.self) == name {
                        return DesktopKey(code: code, implicit: modifiers)
                    }
                }
            }
            throw unsupportedKey
        }
    }

    private static var unsupportedKey: RPCError {
        RPCError(code: .invalidArgument, message: "Key is unsupported on the active macOS keyboard layout")
    }

    private static let namedKeys: [String: CGKeyCode] = [
        "Enter": 36, "Tab": 48, " ": 49, "Backspace": 51, "Escape": 53,
        "CapsLock": 57, "Home": 115, "PageUp": 116, "Delete": 117, "End": 119, "PageDown": 121,
        "ArrowLeft": 123, "ArrowRight": 124, "ArrowDown": 125, "ArrowUp": 126,
        "F1": 122, "F2": 120, "F3": 99, "F4": 118, "F5": 96, "F6": 97,
        "F7": 98, "F8": 100, "F9": 101, "F10": 109, "F11": 103, "F12": 111,
        "F13": 105, "F14": 107, "F15": 113, "F16": 106, "F17": 64, "F18": 79, "F19": 80, "F20": 90,
    ]
}
