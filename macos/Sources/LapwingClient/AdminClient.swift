import Foundation

public struct GatewayWriteResponse: Codable, Equatable, Sendable {
    public let success: Bool?
    public let paused: Bool?
    public let restartRequired: Bool?
    public let message: String?

    enum CodingKeys: String, CodingKey {
        case success, paused, message
        case restartRequired = "restart_required"
    }
}

public struct BackupImportResponse: Codable, Equatable, Sendable {
    public let success: Bool
    public let providerCount: Int?
    public let restartRequired: Bool?
    public let message: String?

    enum CodingKeys: String, CodingKey {
        case success, message
        case providerCount = "provider_count"
        case restartRequired = "restart_required"
    }
}

public struct LogsClearResponse: Codable, Equatable, Sendable {
    public let success: Bool
    public let message: String?
}

/// HTTP client for the daemon's localhost admin API.
/// Reads the per-boot `admin.token` (0600) and sends `X-Lapwing-Token`.
/// The token is never logged or exposed in errors.
public struct AdminClient: Sendable {
    public let baseURL: URL
    public let tokenURL: URL
    private let session: URLSession

    public init(port: UInt16 = LapwingPaths.port(), dataDir: URL = LapwingPaths.dataDir()) {
        self.baseURL = URL(string: "http://127.0.0.1:\(port)")!
        self.tokenURL = LapwingPaths.adminTokenURL(dataDir: dataDir)
        self.session = .shared
    }

    public init(baseURL: URL, tokenURL: URL) {
        self.baseURL = baseURL
        self.tokenURL = tokenURL
        self.session = .shared
    }

    // MARK: - Endpoints

    public func health() async throws -> HealthResponse {
        try await get("/api/health")
    }

    public func config() async throws -> ConfigResponse {
        try await get("/api/config")
    }

    public func models(
        offset: Int = 0,
        limit: Int = 100,
        q: String? = nil,
        provider: String? = nil,
        free: Bool? = nil
    ) async throws -> ModelsPage {
        var query = [
            URLQueryItem(name: "offset", value: String(offset)),
            URLQueryItem(name: "limit", value: String(limit))
        ]
        if let q, !q.isEmpty { query.append(URLQueryItem(name: "q", value: q)) }
        if let provider, !provider.isEmpty {
            query.append(URLQueryItem(name: "provider", value: provider))
        }
        if let free { query.append(URLQueryItem(name: "free", value: free ? "true" : "false")) }
        return try await get("/api/models", query: query)
    }

    public func routes() async throws -> RoutesResponse {
        try await get("/api/routes")
    }

    public func stats() async throws -> StatsResponse {
        try await get("/api/stats")
    }

    public func logs(
        page: Int = 1,
        pageSize: Int = 20,
        provider: String? = nil,
        model: String? = nil,
        range: String? = nil,
        keyword: String? = nil
    ) async throws -> LogsResponse {
        var query = [
            URLQueryItem(name: "page", value: String(page)),
            URLQueryItem(name: "page_size", value: String(pageSize))
        ]
        if let provider, !provider.isEmpty { query.append(URLQueryItem(name: "provider", value: provider)) }
        if let model, !model.isEmpty { query.append(URLQueryItem(name: "model", value: model)) }
        if let range, !range.isEmpty { query.append(URLQueryItem(name: "range", value: range)) }
        if let keyword, !keyword.isEmpty { query.append(URLQueryItem(name: "keyword", value: keyword)) }
        return try await get("/api/logs", query: query)
    }

    public func chart(range: String = "24h") async throws -> ChartData {
        try await get("/api/chart", query: [URLQueryItem(name: "range", value: range)])
    }

    public func clearLogs() async throws -> LogsClearResponse {
        try await send(method: "POST", path: "/api/logs/clear")
    }

    public func reload() async throws -> GatewayWriteResponse {
        try await send(method: "POST", path: "/api/gateway/reload")
    }

    public func toggleGateway() async throws -> GatewayWriteResponse {
        try await send(method: "POST", path: "/api/gateway/toggle")
    }

    public func stopGateway() async throws -> GatewayWriteResponse {
        try await send(method: "POST", path: "/api/gateway/stop")
    }

    public func backupPreview(content: String, passphrase: String) async throws -> BackupPreview {
        let body = try JSONSerialization.data(withJSONObject: [
            "content": content,
            "passphrase": passphrase
        ])
        return try await send(method: "POST", path: "/api/backup/preview", body: body)
    }

    public func backupExport(
        passphrase: String,
        includeSecrets: Bool
    ) async throws -> BackupExportResponse {
        let body = try JSONSerialization.data(withJSONObject: [
            "passphrase": passphrase,
            "include_secrets": includeSecrets
        ])
        return try await send(method: "POST", path: "/api/backup/export", body: body)
    }

    public func backupImport(
        content: String,
        passphrase: String,
        mode: String = "merge",
        applyDeviceSettings: Bool = false
    ) async throws -> BackupImportResponse {
        let body = try JSONSerialization.data(withJSONObject: [
            "content": content,
            "passphrase": passphrase,
            "mode": mode,
            "apply_device_settings": applyDeviceSettings
        ])
        return try await send(method: "POST", path: "/api/backup/import", body: body)
    }

    // MARK: - Transport

    private func get<T: Decodable>(_ path: String, query: [URLQueryItem] = []) async throws -> T {
        try await send(method: "GET", path: path, query: query)
    }

    private func send<T: Decodable>(
        method: String,
        path: String,
        query: [URLQueryItem] = [],
        body: Data? = nil
    ) async throws -> T {
        let data = try await requestData(method: method, path: path, query: query, body: body)
        do {
            return try JSONDecoder().decode(T.self, from: data)
        } catch {
            throw LapwingClientError.invalidResponse(error.localizedDescription)
        }
    }

    private func requestData(
        method: String,
        path: String,
        query: [URLQueryItem],
        body: Data?
    ) async throws -> Data {
        var components = URLComponents(url: baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)
        if !query.isEmpty { components?.queryItems = query }
        guard let url = components?.url else {
            throw LapwingClientError.invalidResponse("bad URL for \(path)")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.timeoutInterval = 10
        if let token = readAdminToken() {
            request.setValue(token, forHTTPHeaderField: "X-Lapwing-Token")
        }
        if let body {
            request.httpBody = body
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw LapwingClientError.invalidResponse("non-HTTP response")
        }
        guard (200..<300).contains(http.statusCode) else {
            let message = Self.errorMessage(from: data) ?? "request failed"
            throw LapwingClientError.httpStatus(http.statusCode, message)
        }
        return data
    }

    /// Read the per-boot admin token. Returns nil when the file is absent.
    public func readAdminToken() -> String? {
        guard let raw = try? String(contentsOf: tokenURL, encoding: .utf8) else {
            return nil
        }
        let token = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return token.isEmpty ? nil : token
    }

    private static func errorMessage(from data: Data) -> String? {
        guard let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return String(data: data, encoding: .utf8)
        }
        if let message = object["message"] as? String { return message }
        if let error = object["error"] as? String { return error }
        if let nested = object["error"] as? [String: Any],
           let message = nested["message"] as? String {
            return message
        }
        return nil
    }
}
