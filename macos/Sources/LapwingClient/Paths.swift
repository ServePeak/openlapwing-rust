import Foundation

/// Data-directory and per-boot file resolution mirroring `rust/src/paths.rs`.
public enum LapwingPaths {
    public static let defaultPort: UInt16 = 8399
    public static let dbFileName = "gateway.db"
    public static let configFileName = "config.toml"
    public static let lockFileName = "lapwing.lock"
    public static let controlSocketName = "control.sock"
    public static let adminTokenName = "admin.token"

    public static func dataDir(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL {
        for key in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
            if let value = environment[key]?.trimmingCharacters(in: .whitespacesAndNewlines),
               !value.isEmpty {
                return URL(fileURLWithPath: value, isDirectory: true)
            }
        }
        if environment["GATEWAY_ENV"] == "development" {
            return URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        }
        let home = environment["HOME"] ?? NSHomeDirectory()
        return URL(fileURLWithPath: home, isDirectory: true).appendingPathComponent(".lapwing", isDirectory: true)
    }

    public static func controlSocketURL(dataDir: URL) -> URL {
        dataDir.appendingPathComponent(controlSocketName)
    }

    public static func adminTokenURL(dataDir: URL) -> URL {
        dataDir.appendingPathComponent(adminTokenName)
    }

    public static func port(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> UInt16 {
        if let raw = environment["PORT"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           let parsed = UInt16(raw), parsed > 0 {
            return parsed
        }
        return defaultPort
    }
}
