import Foundation
import Darwin

public enum LapwingClientError: LocalizedError {
    case socketPathTooLong(String)
    case connectFailed(String, Int32)
    case ioFailed(String, Int32)
    case timeout(String)
    case emptyReply(String)
    case httpStatus(Int, String)
    case invalidResponse(String)
    case missingFile(String)

    public var errorDescription: String? {
        switch self {
        case .socketPathTooLong(let path):
            return "control socket path is too long: \(path)"
        case .connectFailed(let path, let code):
            return "cannot connect to \(path): \(String(cString: strerror(code)))"
        case .ioFailed(let what, let code):
            return "\(what) failed: \(String(cString: strerror(code)))"
        case .timeout(let what):
            return "\(what) timed out"
        case .emptyReply(let path):
            return "empty reply from \(path)"
        case .httpStatus(let code, let message):
            return "HTTP \(code): \(message)"
        case .invalidResponse(let message):
            return "invalid response: \(message)"
        case .missingFile(let path):
            return "missing file: \(path)"
        }
    }
}

/// Response from the daemon's Unix control socket (`control.sock`).
public struct ControlResponse: Codable, Equatable, Sendable {
    public let ok: Bool
    public let status: String?
    public let version: String?
    public let port: UInt16?
    public let providers: Int?
    public let models: Int?
    public let routes: Int?
    public let error: String?

    public init(
        ok: Bool,
        status: String? = nil,
        version: String? = nil,
        port: UInt16? = nil,
        providers: Int? = nil,
        models: Int? = nil,
        routes: Int? = nil,
        error: String? = nil
    ) {
        self.ok = ok
        self.status = status
        self.version = version
        self.port = port
        self.providers = providers
        self.models = models
        self.routes = routes
        self.error = error
    }
}

public enum ControlCommand: String, Sendable {
    case ping
    case health
    case reload
    case shutdown
}

/// Synchronous Unix-socket client for the daemon control socket.
/// One request line per connection, one JSON response line.
public struct ControlClient: Sendable {
    public let socketPath: String
    public let timeout: TimeInterval

    public init(dataDir: URL = LapwingPaths.dataDir(), timeout: TimeInterval = 3) {
        self.socketPath = LapwingPaths.controlSocketURL(dataDir: dataDir).path
        self.timeout = timeout
    }

    public init(socketPath: String, timeout: TimeInterval = 3) {
        self.socketPath = socketPath
        self.timeout = timeout
    }

    public func send(_ command: ControlCommand) throws -> ControlResponse {
        try send(rawCommand: command.rawValue)
    }

    public func send(rawCommand: String) throws -> ControlResponse {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw LapwingClientError.ioFailed("socket", errno)
        }
        defer { Darwin.close(fd) }

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(socketPath.utf8)
        let capacity = MemoryLayout.size(ofValue: address.sun_path)
        guard pathBytes.count < capacity else {
            throw LapwingClientError.socketPathTooLong(socketPath)
        }
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            raw.copyBytes(from: pathBytes)
            raw[pathBytes.count] = 0
        }

        var timeoutValue = timeval(
            tv_sec: Int(timeout),
            tv_usec: Int32((timeout - floor(timeout)) * 1_000_000)
        )
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeoutValue, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeoutValue, socklen_t(MemoryLayout<timeval>.size))

        let connectResult = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockaddrPointer in
                Darwin.connect(fd, sockaddrPointer, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connectResult == 0 else {
            throw LapwingClientError.connectFailed(socketPath, errno)
        }

        let requestLine = "{\"cmd\":\"\(escapeJSON(rawCommand))\"}\n"
        try writeAll(fd: fd, data: Data(requestLine.utf8))

        var response = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let count = Darwin.read(fd, &buffer, buffer.count)
            if count < 0 {
                if errno == EAGAIN || errno == EWOULDBLOCK {
                    throw LapwingClientError.timeout("control.sock reply")
                }
                if errno == EINTR { continue }
                throw LapwingClientError.ioFailed("read", errno)
            }
            if count == 0 { break }
            response.append(contentsOf: buffer.prefix(count))
            if response.contains(UInt8(ascii: "\n")) { break }
            if response.count > 1 << 20 { break }
        }

        guard let text = String(data: response, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !text.isEmpty else {
            throw LapwingClientError.emptyReply(socketPath)
        }
        do {
            return try JSONDecoder().decode(ControlResponse.self, from: Data(text.utf8))
        } catch {
            throw LapwingClientError.invalidResponse(error.localizedDescription)
        }
    }

    private func writeAll(fd: Int32, data: Data) throws {
        var sent = 0
        let bytes = [UInt8](data)
        while sent < bytes.count {
            let count = bytes.withUnsafeBytes { raw in
                Darwin.write(fd, raw.baseAddress!.advanced(by: sent), bytes.count - sent)
            }
            if count < 0 {
                if errno == EINTR { continue }
                if errno == EAGAIN || errno == EWOULDBLOCK {
                    throw LapwingClientError.timeout("control.sock request")
                }
                throw LapwingClientError.ioFailed("write", errno)
            }
            sent += count
        }
    }

    private func escapeJSON(_ value: String) -> String {
        value
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
    }
}
