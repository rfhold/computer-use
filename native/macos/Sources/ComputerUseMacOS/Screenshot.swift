import AppKit
import GRPCCore
import ImageIO
import ScreenCaptureKit
import UniformTypeIdentifiers

@MainActor
enum Screenshot {
    private static let maxPNGBytes = 11 * 1024 * 1024
    private static var requestedPermission = false

    static func capture(_ target: ComputerUse_V1_ScreenshotTarget) async throws -> Data {
        guard target == .focusedWindow || target == .focusedScreen else {
            throw RPCError(code: .invalidArgument, message: "Select a focused window or display")
        }
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(8)
        try checkPermission()

        let front = frontWindow()
        let png: Data
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                true, onScreenWindowsOnly: true
            )
            let filter = try makeFilter(target, content: content, front: front)
            let configuration = SCStreamConfiguration()
            let scale = CGFloat(filter.pointPixelScale)
            let width = (filter.contentRect.width * scale).rounded()
            let height = (filter.contentRect.height * scale).rounded()
            guard let pixelWidth = Int(exactly: width), let pixelHeight = Int(exactly: height),
                  pixelWidth > 0, pixelHeight > 0
            else {
                throw RPCError(code: .failedPrecondition, message: "The capture target has no image area")
            }
            configuration.width = pixelWidth
            configuration.height = pixelHeight
            configuration.showsCursor = false
            configuration.ignoreShadowsSingleWindow = true
            let image = try await SCScreenshotManager.captureImage(
                contentFilter: filter, configuration: configuration
            )
            png = try encodePNG(image)
        } catch let error as RPCError {
            throw error
        } catch {
            throw RPCError(code: .internalError, message: "Screen capture failed: \(error.localizedDescription)")
        }

        try Task.checkCancellation()
        guard clock.now < deadline else {
            throw RPCError(code: .deadlineExceeded, message: "Screen capture timed out")
        }
        let clipboard = NSPasteboard.general
        let item = NSPasteboardItem()
        guard item.setData(png, forType: .png) else {
            throw RPCError(code: .internalError, message: "Could not prepare the screenshot for the clipboard")
        }
        clipboard.clearContents()
        guard clipboard.writeObjects([item]) else {
            throw RPCError(code: .internalError, message: "Could not copy the screenshot to the clipboard")
        }
        return png
    }

    private static func checkPermission() throws {
        if CGPreflightScreenCaptureAccess() { return }
        if !requestedPermission {
            requestedPermission = true
            if CGRequestScreenCaptureAccess() { return }
        }
        throw RPCError(
            code: .permissionDenied,
            message: "Allow Screen & System Audio Recording for the backend or its launcher in System Settings, then restart the backend"
        )
    }

    private static func frontWindow() -> (id: CGWindowID, bounds: CGRect)? {
        guard let pid = NSWorkspace.shared.frontmostApplication?.processIdentifier,
              let windows = CGWindowListCopyWindowInfo(
                  [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
              ) as? [[String: Any]]
        else { return nil }
        for window in windows {
            if window[kCGWindowOwnerPID as String] as? pid_t == pid,
               window[kCGWindowLayer as String] as? Int == 0,
               let id = window[kCGWindowNumber as String] as? CGWindowID,
               let values = window[kCGWindowBounds as String] as? [String: Any],
               let bounds = CGRect(dictionaryRepresentation: values as CFDictionary),
               !bounds.isEmpty {
                return (id, bounds)
            }
        }
        return nil
    }

    private static func makeFilter(
        _ target: ComputerUse_V1_ScreenshotTarget,
        content: SCShareableContent,
        front: (id: CGWindowID, bounds: CGRect)?
    ) throws -> SCContentFilter {
        if target == .focusedWindow {
            guard let window = content.windows.first(where: { $0.windowID == front?.id }) else {
                throw RPCError(code: .failedPrecondition, message: "The frontmost app has no capturable focused window")
            }
            return SCContentFilter(desktopIndependentWindow: window)
        }

        var selected = content.displays.first { $0.displayID == CGMainDisplayID() }
        if let window = front {
            var maxArea: CGFloat = 0
            for display in content.displays {
                let overlap = CGDisplayBounds(display.displayID).intersection(window.bounds)
                guard !overlap.isEmpty else { continue }
                let area = overlap.width * overlap.height
                if area > maxArea {
                    selected = display
                    maxArea = area
                }
            }
        }
        guard let display = selected else {
            throw RPCError(code: .failedPrecondition, message: "No focused display is available")
        }
        return SCContentFilter(display: display, excludingWindows: [])
    }

    private static func encodePNG(_ image: CGImage) throws -> Data {
        let data = NSMutableData()
        guard let encoder = CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil)
        else {
            throw RPCError(code: .internalError, message: "Could not create the screenshot PNG encoder")
        }
        CGImageDestinationAddImage(encoder, image, nil)
        guard CGImageDestinationFinalize(encoder), data.length > 0 else {
            throw RPCError(code: .internalError, message: "Could not encode the screenshot as PNG")
        }
        guard data.length <= maxPNGBytes else {
            throw RPCError(code: .resourceExhausted, message: "Screenshot PNG exceeds the 11 MiB limit")
        }
        return data as Data
    }
}
