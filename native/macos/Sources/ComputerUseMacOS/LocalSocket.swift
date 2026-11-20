import Darwin
import Foundation

struct LocalSocket {
    let descriptor: Int32
    private let path: String
    private let device: dev_t
    private let inode: ino_t

    init(runtimeDirectory override: String?) throws {
        let runtimeDirectory = try override ?? Self.systemRuntimeDirectory()
        guard runtimeDirectory.hasPrefix("/"),
              !runtimeDirectory.utf8.contains(0)
        else {
            throw SocketError("runtime directory (XDG_RUNTIME_DIR or system default) must be an absolute path")
        }
        // Strip trailing slashes and "." without resolving a final symlink.
        let directory = "/" + runtimeDirectory.split(separator: "/")
            .filter { $0 != "." }.joined(separator: "/")
        var info = stat()
        guard lstat(directory, &info) == 0,
              info.st_mode & S_IFMT == S_IFDIR,
              info.st_uid == geteuid(), info.st_mode & 0o7777 == 0o700
        else {
            throw SocketError("runtime directory \(directory) must be a real directory owned by this user with mode 0700")
        }

        let path = directory + "/computer-use.sock"
        var address = sockaddr_un()
        guard path.utf8.count < MemoryLayout.size(ofValue: address.sun_path) else {
            throw SocketError("Unix socket path is too long: \(path)")
        }
        address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        address.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: path.utf8) }

        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw SocketError.system("socket") }
        var transferred = false
        defer { if !transferred { close(fd) } }
        guard fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 else {
            throw SocketError.system("fcntl")
        }
        // Bind directly: the gRPC path initializer unlinks existing entries.
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(addressLength))
            }
        }
        guard bound == 0 else { throw SocketError.system("bind \(path)") }
        guard lstat(path, &info) == 0 else { throw SocketError.system("lstat \(path)") }
        self.descriptor = fd
        self.path = path
        self.device = info.st_dev
        self.inode = info.st_ino
        guard listen(fd, SOMAXCONN) == 0 else {
            let error = SocketError.system("listen \(path)")
            remove()
            throw error
        }
        transferred = true
    }

    private static func systemRuntimeDirectory() throws -> String {
        let unavailable = SocketError("could not determine the macOS per-user temp directory")
        let size = confstr(_CS_DARWIN_USER_TEMP_DIR, nil, 0)
        guard size > 1 else { throw unavailable }
        var buffer = [UInt8](repeating: 0, count: size)
        let written = buffer.withUnsafeMutableBytes {
            confstr(_CS_DARWIN_USER_TEMP_DIR, $0.baseAddress?.assumingMemoryBound(to: CChar.self), size)
        }
        guard written > 1, written <= size, buffer[written - 1] == 0,
              let directory = String(validating: buffer.prefix(written - 1), as: UTF8.self)
        else { throw unavailable }
        return directory
    }

    func remove() {
        var info = stat()
        if lstat(path, &info) == 0, info.st_mode & S_IFMT == S_IFSOCK,
           info.st_dev == device, info.st_ino == inode {
            unlink(path)
        }
    }
}

private let addressLength = MemoryLayout<sockaddr_un>.size

private struct SocketError: LocalizedError {
    let errorDescription: String?

    init(_ message: String) { errorDescription = message }

    static func system(_ operation: String) -> Self {
        Self("\(operation): \(String(cString: strerror(errno)))")
    }
}
