import AppKit
import Darwin
import GRPCCore

@MainActor
final class DesktopActions {
    private let input: InteractionInput
    private let read: () -> String?
    private let write: @MainActor (String) throws -> Void
    private let resolveApp: (String) -> URL?
    private let open: (URL) -> Bool

    init(
        input: InteractionInput,
        read: @escaping () -> String? = { NSPasteboard.general.string(forType: .string) },
        write: @escaping @MainActor (String) throws -> Void = DesktopActions.writeText,
        resolveApp: @escaping (String) -> URL? = { NSWorkspace.shared.urlForApplication(withBundleIdentifier: $0) },
        open: @escaping (URL) -> Bool = { NSWorkspace.shared.open($0) }
    ) {
        self.input = input
        self.read = read
        self.write = write
        self.resolveApp = resolveApp
        self.open = open
    }

    func capabilities() -> ComputerUse_V1_GetDesktopCapabilitiesResponse {
        var response = ComputerUse_V1_GetDesktopCapabilitiesResponse()
        response.clipboardCopy = .supported
        response.clipboardRead = .supported
        response.clipboardPaste = input.isAllowed ? .supported : .requiresPermission
        response.osOpen = .supported
        return response
    }

    func copy(_ text: String) throws {
        try Self.validateText(text)
        try Task.checkCancellation()
        try write(text)
    }

    func readText() throws -> ComputerUse_V1_ClipboardReadResponse {
        try Task.checkCancellation()
        var response = ComputerUse_V1_ClipboardReadResponse()
        if let text = read() {
            guard text.utf8.count <= 65_536 else {
                throw RPCError(code: .resourceExhausted, message: "Clipboard text exceeds 65536 UTF-8 bytes")
            }
            response.text = text
        }
        return response
    }

    func paste(_ text: String?) async throws -> ComputerUse_V1_ClipboardPasteResponse {
        if let text { try Self.validateText(text) }
        var request = ComputerUse_V1_PerformActionRequest()
        // Paste does not create holds.
        request.ownerToken = Data(repeating: 0, count: 32)
        request.pressKeys.keys = ["Meta", "v"]
        let result = try await input.perform(request, preparePaste: {
            guard let text else { return false }
            try self.write(text)
            return true
        }, lookup: { _ in throw InteractionValidation.invalid("Paste does not use capture coordinates") },
           verify: { _ in })
        var response = ComputerUse_V1_ClipboardPasteResponse()
        response.outcome = result.outcome
        return response
    }

    func openTarget(_ target: ComputerUse_V1_OsOpenRequest.OneOf_Target?) throws {
        try Task.checkCancellation()
        let url: URL
        switch target {
        case .url(let text):
            guard Self.validTarget(text),
                  let components = URLComponents(string: text),
                  let scheme = components.scheme?.lowercased(), scheme == "https" || scheme == "http",
                  let host = components.host, !host.isEmpty, components.user == nil, components.password == nil,
                  let parsed = components.url else {
                throw InteractionValidation.invalid("Expected an HTTP(S) URL with a host and no credentials")
            }
            url = parsed
        case .path(let path):
            guard Self.validTarget(path), path.hasPrefix("/") else {
                throw InteractionValidation.invalid("Expected an absolute file or folder path")
            }
            var info = stat()
            guard stat(path, &info) == 0 else {
                throw RPCError(code: .notFound, message: "File or folder not found")
            }
            let kind = info.st_mode & S_IFMT
            guard kind == S_IFREG || kind == S_IFDIR else {
                throw InteractionValidation.invalid("Expected a regular file or folder")
            }
            url = URL(fileURLWithPath: path)
        case .bundleID(let id):
            guard (1...255).contains(id.utf8.count), id.utf8.allSatisfy({
                (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 46
            }) else {
                throw InteractionValidation.invalid("Expected an application bundle ID")
            }
            guard let app = resolveApp(id) else {
                throw RPCError(code: .notFound, message: "Application bundle ID not found")
            }
            url = app
        case nil:
            throw InteractionValidation.invalid("Expected a URL, path, or application bundle ID")
        }
        guard open(url) else { throw RPCError(code: .failedPrecondition, message: "macOS did not open the target") }
    }

    private static func validTarget(_ text: String) -> Bool {
        (1...8192).contains(text.utf8.count) && !text.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    }

    private static func validateText(_ text: String) throws {
        guard text.utf8.count <= 65_536 else {
            throw InteractionValidation.invalid("Expected at most 65536 UTF-8 bytes of text")
        }
    }

    private static func writeText(_ text: String) throws {
        let item = NSPasteboardItem()
        guard item.setString(text, forType: .string) else {
            throw RPCError(code: .internalError, message: "Could not prepare clipboard text")
        }
        let clipboard = NSPasteboard.general
        clipboard.clearContents()
        guard clipboard.writeObjects([item]) else {
            throw RPCError(code: .internalError, message: "Could not write clipboard text")
        }
    }
}

struct DesktopService: ComputerUse_V1_DesktopService.SimpleServiceProtocol {
    let actions: DesktopActions

    func getDesktopCapabilities(
        request: ComputerUse_V1_GetDesktopCapabilitiesRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_GetDesktopCapabilitiesResponse {
        await actions.capabilities()
    }

    func clipboardCopy(
        request: ComputerUse_V1_ClipboardCopyRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_ClipboardCopyResponse {
        try await actions.copy(request.text)
        return ComputerUse_V1_ClipboardCopyResponse()
    }

    func clipboardRead(
        request: ComputerUse_V1_ClipboardReadRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_ClipboardReadResponse {
        try await actions.readText()
    }

    func clipboardPaste(
        request: ComputerUse_V1_ClipboardPasteRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_ClipboardPasteResponse {
        try await actions.paste(request.hasText ? request.text : nil)
    }

    func osOpen(
        request: ComputerUse_V1_OsOpenRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_OsOpenResponse {
        try await actions.openTarget(request.target)
        return ComputerUse_V1_OsOpenResponse()
    }
}
