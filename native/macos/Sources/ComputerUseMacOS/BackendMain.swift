import Darwin
import Dispatch
import Foundation
import GRPCCore
import GRPCNIOTransportHTTP2

@main
struct BackendMain {
    static func main() async {
        do {
            try await run()
        } catch {
            FileHandle.standardError.write(Data("macOS backend: \(error.localizedDescription)\n".utf8))
            exit(EXIT_FAILURE)
        }
    }

    private static func run() async throws {
        let socket = try LocalSocket(runtimeDirectory: ProcessInfo.processInfo.environment["XDG_RUNTIME_DIR"])
        defer { socket.remove() }
        let transport = HTTP2ServerTransport.Posix(
            listeningSocketDescriptor: Int(socket.descriptor),
            transportSecurity: .plaintext
        )
        let server = GRPCServer(transport: transport, services: [BackendService()])
        let serving = Task { try await server.serve() }
        let signals = [SIGINT, SIGTERM].map { signalNumber in
            signal(signalNumber, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: signalNumber, queue: .global())
            source.setEventHandler {
                server.beginGracefulShutdown()
                DispatchQueue.global().asyncAfter(deadline: .now() + .seconds(2)) {
                    serving.cancel()
                }
            }
            source.activate()
            return source
        }
        defer { signals.forEach { $0.cancel() } }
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
