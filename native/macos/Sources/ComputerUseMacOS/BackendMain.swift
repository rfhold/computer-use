import AppKit
import Darwin
import Dispatch
import Foundation
import GRPCCore
import GRPCNIOTransportHTTP2

@main
struct BackendMain {
    @MainActor
    static func main() async {
        if Bundle.main.object(forInfoDictionaryKey: "CFBundlePackageType") as? String == "APPL" {
            runApplication()
        } else {
            exit(await runBackend())
        }
    }

    @MainActor
    private static func runApplication() {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        let menu = MenuBar()
        app.delegate = menu
        Task {
            let status = await runBackend(menu: menu)
            menu.finishTermination()
            exit(status)
        }
        app.run()
    }

    @MainActor
    private static func runBackend(menu: MenuBar? = nil) async -> Int32 {
        do {
            try await run(menu: menu)
            return EXIT_SUCCESS
        } catch {
            FileHandle.standardError.write(Data("macOS backend: \(error.localizedDescription)\n".utf8))
            return EXIT_FAILURE
        }
    }

    @MainActor
    private static func run(menu: MenuBar?) async throws {
        let socket = try LocalSocket(runtimeDirectory: ProcessInfo.processInfo.environment["XDG_RUNTIME_DIR"])
        defer { socket.remove() }
        let transport = HTTP2ServerTransport.Posix(
            listeningSocketDescriptor: Int(socket.descriptor),
            transportSecurity: .plaintext
        )
        let tracksDisplays = DisplayLayout.startTracking()
        defer { if tracksDisplays { DisplayLayout.stopTracking() } }
        let input = InteractionInput()
        let desktop = DesktopInteraction(input: input, tracksDisplays: tracksDisplays)
        defer { desktop.shutdown() }
        let server = GRPCServer(transport: transport, services: [
            BackendService(), InteractionService(desktop: desktop),
            DesktopService(actions: DesktopActions(input: input)),
        ])
        let serving = Task { try await server.serve() }
        let shutdown: @Sendable () -> Void = {
            Task { @MainActor in
                desktop.shutdown()
                server.beginGracefulShutdown()
                DispatchQueue.global().asyncAfter(deadline: .now() + .seconds(2)) {
                    serving.cancel()
                }
            }
        }
        let signals = [SIGINT, SIGTERM].map { signalNumber in
            signal(signalNumber, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: signalNumber, queue: .global())
            source.setEventHandler(handler: shutdown)
            source.activate()
            return source
        }
        defer { signals.forEach { $0.cancel() } }
        menu?.install(shutdown: shutdown)
        try await serving.value
    }
}

private struct BackendService: ComputerUse_V1_Backend.SimpleServiceProtocol {
    func status(
        request: ComputerUse_V1_StatusRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_StatusResponse {
        var response = ComputerUse_V1_StatusResponse()
        response.platform = "macos"
        return response
    }

    func screenshot(
        request: ComputerUse_V1_ScreenshotRequest, context: ServerContext
    ) async throws -> ComputerUse_V1_ScreenshotResponse {
        var response = ComputerUse_V1_ScreenshotResponse()
        response.png = try await Screenshot.capture(request.target)
        return response
    }
}
