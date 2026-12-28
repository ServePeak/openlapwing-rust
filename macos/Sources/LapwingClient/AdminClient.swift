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

public struct LocalGCPADCInfo: Codable, Equatable, Sendable {
    public let found: Bool
    public let type: String?
    public let projectID: String?
    public let clientEmail: String?
    public let displayPath: String?

    enum CodingKeys: String, CodingKey {
        case found, type
        case projectID = "project_id"
        case clientEmail = "client_email"
        case displayPath = "display_path"
    }
}

public struct ImportedGCPADC: Codable, Equatable, Sendable {
    public let credentialsJSON: String
    public let projectID: String?
    public let type: String?
    public let displayPath: String?

    enum CodingKeys: String, CodingKey {
        case type
        case credentialsJSON = "credentials_json"
        case projectID = "project_id"
        case displayPath = "display_path"
    }
}

public struct UISettingsResponse: Codable, Equatable, Sendable {
    public let language: String?
}

/// HTTP client for the daemon's localhost admin & playground API.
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

    // MARK: - Core Gateway

    public func health() async throws -> HealthResponse {
        try await get("/api/health")
    }

    public func config() async throws -> ConfigResponse {
        try await get("/api/config")
    }

    public func saveConfig(_ config: DeviceConfig) async throws -> GatewayWriteResponse {
        let body = try JSONEncoder().encode(config)
        return try await send(method: "POST", path: "/api/config", body: body)
    }

    public func saveRoutes(_ routes: [RouteConfig]) async throws -> GatewayWriteResponse {
        // Legacy helper kept for compatibility; prefer createRoute/updateRoute/deleteRoute.
        let wrapper: [String: [RouteConfig]] = ["routes": routes]
        let body = try JSONEncoder().encode(wrapper)
        return try await send(method: "PUT", path: "/api/routes", body: body)
    }

    public func createRoute(_ route: RouteConfig) async throws -> GatewayWriteResponse {
        let body = try JSONEncoder().encode(route)
        return try await send(method: "POST", path: "/api/routes", body: body)
    }

    public func updateRoute(originalID: String, route: RouteConfig) async throws -> GatewayWriteResponse {
        struct PutPayload: Encodable {
            let original_id: String
            let route: RouteConfig
        }
        let body = try JSONEncoder().encode(PutPayload(original_id: originalID, route: route))
        return try await send(method: "PUT", path: "/api/routes", body: body)
    }

    public func deleteRoute(id: String) async throws -> GatewayWriteResponse {
        let data = try await requestData(
            method: "DELETE",
            path: "/api/routes",
            query: [URLQueryItem(name: "id", value: id)],
            body: nil,
            timeout: 15
        )
        return try JSONDecoder().decode(GatewayWriteResponse.self, from: data)
    }

    public func models(
        offset: Int = 0,
        limit: Int = 100,
        q: String? = nil,
        provider: String? = nil,
        free: Bool? = nil,
        all: Bool = false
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
        if all { query.append(URLQueryItem(name: "all", value: "true")) }
        return try await get("/api/models", query: query)
    }

    public func modelScores() async throws -> ModelScoresResponse {
        try await get("/api/models/scores")
    }

    public func routes() async throws -> RoutesResponse {
        try await get("/api/routes")
    }

    public func stats() async throws -> StatsResponse {
        try await get("/api/stats")
    }

    public func chart(range: String = "24h", source: String? = "gateway") async throws -> ChartData {
        var query = [URLQueryItem(name: "range", value: range)]
        if let source, !source.isEmpty {
            query.append(URLQueryItem(name: "source", value: source))
        }
        return try await get("/api/chart", query: query)
    }

    public func checkHealth() async throws -> [String: String] {
        try await get("/api/check-health")
    }

    public func protocolCheck(model: String? = nil, protocolFilter: String? = nil) async throws -> ProtocolCheckResponse {
        var payload: [String: Any] = [:]
        if let model, !model.isEmpty { payload["model"] = model }
        if let protocolFilter, !protocolFilter.isEmpty { payload["protocol"] = protocolFilter }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/gateway/protocol-check", body: body, timeout: 60)
    }

    public func proxyTest(proxyURL: String) async throws -> [String: AnyCodable] {
        let body = try JSONSerialization.data(withJSONObject: ["proxy_url": proxyURL])
        return try await send(method: "POST", path: "/api/proxy/test", body: body, timeout: 20)
    }

    // MARK: - Providers & Models actions

    public func testProvider(_ name: String) async throws -> TestProbeResponse {
        let body = try JSONSerialization.data(withJSONObject: ["provider": name])
        return try await send(method: "POST", path: "/api/providers/test", body: body, timeout: 30)
    }

    public func testModel(provider: String, model: String) async throws -> TestProbeResponse {
        let body = try JSONSerialization.data(withJSONObject: ["provider": provider, "model": model])
        return try await send(method: "POST", path: "/api/models/test", body: body, timeout: 45)
    }

    public func unfreezeProvider(_ name: String?) async throws -> UnfreezeResponse {
        var payload: [String: Any] = [:]
        if let name, !name.isEmpty { payload["provider"] = name }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/providers/unfreeze", body: body)
    }

    public func fetchModels(provider: ProviderRecord) async throws -> FetchModelsResponse {
        var payload: [String: Any] = [
            "name": provider.name,
            "type": provider.type ?? "openai",
            "base_url": provider.baseURL ?? "",
            "api_key": provider.apiKey ?? ""
        ]
        if let projectID = provider.projectID { payload["project_id"] = projectID }
        if let location = provider.location { payload["location"] = location }
        if let creds = provider.credentialsJSON, !creds.isEmpty { payload["credentials_json"] = creds }
        if let authType = provider.authType, !authType.isEmpty { payload["auth_type"] = authType }
        if let headers = provider.customHeaders, !headers.isEmpty { payload["custom_headers"] = headers }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/providers/fetch-models", body: body, timeout: 30)
    }

    public func revealProviderSecret(_ name: String) async throws -> String {
        let body = try JSONSerialization.data(withJSONObject: ["provider": name])
        let res: [String: String] = try await send(method: "POST", path: "/api/providers/secret", body: body)
        return res["api_key"] ?? res["secret"] ?? ""
    }

    public func setModelStatus(provider: String, model: String, disabled: Bool) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: [
            "provider": provider,
            "model": model,
            "disabled": disabled
        ])
        return try await send(method: "POST", path: "/api/providers/models/status", body: body)
    }

    public func setModelContext(provider: String, model: String, context: Int?) async throws -> GatewayWriteResponse {
        let ctxValue: Any = (context ?? 0) > 0 ? (context ?? 0) : NSNull()
        let body = try JSONSerialization.data(withJSONObject: [
            "provider": provider,
            "model": model,
            "model_context": [model: ctxValue]
        ])
        return try await send(method: "POST", path: "/api/providers/models/status", body: body)
    }

    // MARK: - Logs & Analytics

    public func logs(
        page: Int = 1,
        pageSize: Int = 20,
        client: String? = nil,
        provider: String? = nil,
        model: String? = nil,
        status: String? = nil,
        statusCode: String? = nil,
        modality: String? = nil,
        range: String? = nil,
        keyword: String? = nil
    ) async throws -> LogsResponse {
        var query = [
            URLQueryItem(name: "page", value: String(page)),
            URLQueryItem(name: "page_size", value: String(pageSize))
        ]
        if let client, !client.isEmpty { query.append(URLQueryItem(name: "client", value: client)) }
        if let provider, !provider.isEmpty { query.append(URLQueryItem(name: "provider", value: provider)) }
        if let model, !model.isEmpty { query.append(URLQueryItem(name: "model", value: model)) }
        if let status, !status.isEmpty { query.append(URLQueryItem(name: "status", value: status)) }
        if let statusCode, !statusCode.isEmpty { query.append(URLQueryItem(name: "status_code", value: statusCode)) }
        if let modality, !modality.isEmpty { query.append(URLQueryItem(name: "modality", value: modality)) }
        if let range, !range.isEmpty { query.append(URLQueryItem(name: "range", value: range)) }
        if let keyword, !keyword.isEmpty { query.append(URLQueryItem(name: "keyword", value: keyword)) }
        return try await get("/api/logs", query: query)
    }

    public func logsAnalytics(
        range: String = "today",
        client: String? = nil,
        provider: String? = nil,
        model: String? = nil,
        status: String? = nil,
        statusCode: String? = nil,
        modality: String? = nil,
        keyword: String? = nil
    ) async throws -> LogsAnalyticsResponse {
        var query = [URLQueryItem(name: "range", value: range)]
        if let client, !client.isEmpty { query.append(URLQueryItem(name: "client", value: client)) }
        if let provider, !provider.isEmpty { query.append(URLQueryItem(name: "provider", value: provider)) }
        if let model, !model.isEmpty { query.append(URLQueryItem(name: "model", value: model)) }
        if let status, !status.isEmpty { query.append(URLQueryItem(name: "status", value: status)) }
        if let statusCode, !statusCode.isEmpty { query.append(URLQueryItem(name: "status_code", value: statusCode)) }
        if let modality, !modality.isEmpty { query.append(URLQueryItem(name: "modality", value: modality)) }
        if let keyword, !keyword.isEmpty { query.append(URLQueryItem(name: "keyword", value: keyword)) }
        return try await get("/api/logs/analytics", query: query)
    }

    public func clearLogs() async throws -> LogsClearResponse {
        try await send(method: "POST", path: "/api/logs/clear")
    }

    // MARK: - Gateway Lifecycle & Backup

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

    public func backupExport(passphrase: String, includeSecrets: Bool) async throws -> BackupExportResponse {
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

    // MARK: - Agents

    public func agents() async throws -> [AgentInfo] {
        let data = try await requestData(method: "GET", path: "/api/agents", query: [], body: nil, timeout: 15)
        if let direct = try? JSONDecoder().decode([AgentInfo].self, from: data) {
            return direct
        }
        struct Wrapper: Codable { let agents: [AgentInfo]? }
        return (try? JSONDecoder().decode(Wrapper.self, from: data).agents) ?? []
    }

    public func applyAgent(agentID: String, model: String? = nil) async throws -> GatewayWriteResponse {
        var payload: [String: Any] = ["agent": agentID]
        if let model, !model.isEmpty { payload["model"] = model }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/agents/apply", body: body, timeout: 20)
    }

    public func restoreAgent(agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["agent": agentID])
        return try await send(method: "POST", path: "/api/agents/restore", body: body, timeout: 20)
    }

    public func launchAgentTerminal(agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["agent": agentID])
        return try await send(method: "POST", path: "/api/agents/launch-terminal", body: body)
    }

    public func mcpAgentStatus() async throws -> MCPAgentStatusResponse {
        try await get("/api/agents/mcp/status")
    }

    public func applyMCPAgent(agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["agent": agentID])
        return try await send(method: "POST", path: "/api/agents/mcp/apply", body: body)
    }

    public func removeMCPAgent(agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["agent": agentID])
        return try await send(method: "POST", path: "/api/agents/mcp/remove", body: body)
    }

    // MARK: - MCP Library & Templates

    public func mcpLibrary() async throws -> MCPLibraryView {
        try await get("/api/mcp/library")
    }

    public func mcpTemplates() async throws -> MCPTemplatesResponse {
        try await get("/api/mcp/templates")
    }

    public func toggleMCPLibraryServer(name: String, agentID: String, enabled: Bool, force: Bool = false) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: [
            "name": name, "agent_id": agentID, "enabled": enabled, "force": force
        ])
        return try await send(method: "POST", path: "/api/mcp/library/toggle", body: body)
    }

    public func deleteMCPLibraryServer(name: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["name": name])
        return try await send(method: "POST", path: "/api/mcp/library/delete", body: body)
    }

    public func addMCPHubToLibrary() async throws -> [String: AnyCodable] {
        try await send(method: "POST", path: "/api/mcp/library/add-hub", body: Data("{}".utf8))
    }

    public func searchMCPRegistry(query: String) async throws -> [MCPRegistryHit] {
        let data = try await requestData(method: "GET", path: "/api/mcp/registry/search", query: [URLQueryItem(name: "q", value: query)], body: nil, timeout: 15)
        if let direct = try? JSONDecoder().decode([MCPRegistryHit].self, from: data) {
            return direct
        }
        struct Wrapper: Codable { let servers: [MCPRegistryHit]?; let results: [MCPRegistryHit]? }
        let w = try? JSONDecoder().decode(Wrapper.self, from: data)
        return w?.servers ?? w?.results ?? []
    }

    // MARK: - Skills

    public func skills() async throws -> SkillsView {
        try await get("/api/skills")
    }

    public func toggleSkill(name: String, agentID: String, enabled: Bool, confirm: Bool = false) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: [
            "name": name, "agent_id": agentID, "enabled": enabled, "confirm": confirm
        ])
        return try await send(method: "POST", path: "/api/skills/toggle", body: body)
    }

    public func relinkSkill(name: String, agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["name": name, "agent_id": agentID])
        return try await send(method: "POST", path: "/api/skills/relink", body: body)
    }

    public func previewSkills(sourceType: String, input: String) async throws -> Data {
        let body = try JSONSerialization.data(withJSONObject: ["source_type": sourceType, "input": input])
        return try await requestData(method: "POST", path: "/api/skills/preview", query: [], body: body, timeout: 60)
    }

    public func previewSkillsZip(fileURL: URL) async throws -> Data {
        let boundary = "----LapwingBoundary\(UUID().uuidString.replacingOccurrences(of: "-", with: ""))"
        let fileData = try Data(contentsOf: fileURL)
        var body = Data()
        body.append("--\(boundary)\r\n".data(using: .utf8)!)
        body.append("Content-Disposition: form-data; name=\"file\"; filename=\"\(fileURL.lastPathComponent)\"\r\n".data(using: .utf8)!)
        body.append("Content-Type: application/zip\r\n\r\n".data(using: .utf8)!)
        body.append(fileData)
        body.append("\r\n--\(boundary)--\r\n".data(using: .utf8)!)
        return try await requestMultipart(path: "/api/skills/preview", boundary: boundary, body: body, timeout: 60)
    }

    public func uninstallSkill(name: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["name": name])
        return try await send(method: "POST", path: "/api/skills/uninstall", body: body)
    }

    public func searchSkills(query: String) async throws -> [SkillSearchHit] {
        let data = try await requestData(method: "GET", path: "/api/skills/search", query: [URLQueryItem(name: "q", value: query)], body: nil, timeout: 15)
        if let direct = try? JSONDecoder().decode([SkillSearchHit].self, from: data) { return direct }
        struct Wrapper: Codable { let results: [SkillSearchHit]?; let skills: [SkillSearchHit]? }
        let w = try? JSONDecoder().decode(Wrapper.self, from: data)
        return w?.results ?? w?.skills ?? []
    }

    // MARK: - Playground & Media

    public func playgroundChat(
        model: String,
        messages: [[String: String]],
        temperature: Double? = nil,
        maxTokens: Int? = nil
    ) async throws -> (text: String, latencyMS: Int, usage: String) {
        let start = Date()
        var payload: [String: Any] = [
            "model": model,
            "messages": messages,
            "stream": false
        ]
        if let temperature { payload["temperature"] = temperature }
        if let maxTokens, maxTokens > 0 { payload["max_tokens"] = maxTokens }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let data = try await requestData(method: "POST", path: "/api/playground/chat", query: [], body: body, timeout: 120)
        let ms = Int(Date().timeIntervalSince(start) * 1000)
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return (String(data: data, encoding: .utf8) ?? "", ms, "")
        }
        let choices = obj["choices"] as? [[String: Any]]
        let msg = choices?.first?["message"] as? [String: Any]
        let content = (msg?["content"] as? String) ?? ""
        var usageStr = ""
        if let u = obj["usage"] as? [String: Any] {
            let pt = u["prompt_tokens"] as? Int ?? 0
            let ct = u["completion_tokens"] as? Int ?? 0
            let tt = u["total_tokens"] as? Int ?? (pt + ct)
            usageStr = "\(pt) in / \(ct) out / \(tt) total"
        }
        return (content, ms, usageStr)
    }

    public func generateImage(model: String, prompt: String, size: String = "1024x1024") async throws -> ImageGenResult {
        let body = try JSONSerialization.data(withJSONObject: ["model": model, "prompt": prompt, "size": size])
        return try await send(method: "POST", path: "/api/playground/images", body: body, timeout: 120)
    }

    public func generateSpeech(model: String, input: String, voice: String = "alloy") async throws -> Data {
        let body = try JSONSerialization.data(withJSONObject: ["model": model, "input": input, "voice": voice])
        return try await requestData(method: "POST", path: "/api/playground/audio/speech", query: [], body: body, timeout: 120)
    }

    public func generateMusic(model: String, prompt: String, durationSeconds: Int = 15) async throws -> [String: AnyCodable] {
        let body = try JSONSerialization.data(withJSONObject: ["model": model, "prompt": prompt, "duration_seconds": durationSeconds])
        return try await send(method: "POST", path: "/api/playground/audio/music", body: body, timeout: 120)
    }

    public func generateVideo(model: String, prompt: String) async throws -> MediaTask {
        let body = try JSONSerialization.data(withJSONObject: ["model": model, "prompt": prompt])
        return try await send(method: "POST", path: "/api/playground/videos", body: body, timeout: 120)
    }

    public func applyAgentProvider(agentID: String, provider: String, model: String? = nil) async throws -> GatewayWriteResponse {
        var payload: [String: Any] = ["agent": agentID, "provider": provider]
        if let model, !model.isEmpty { payload["model"] = model }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/agents/apply-provider", body: body, timeout: 20)
    }

    public func testAgent(agentID: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["agent": agentID])
        return try await send(method: "POST", path: "/api/agents/test", body: body, timeout: 30)
    }

    public func upsertMCPLibraryServer(_ payload: [String: Any]) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/mcp/library", body: body)
    }

    public func syncMCPLibrary() async throws -> GatewayWriteResponse {
        try await send(method: "POST", path: "/api/mcp/library/sync")
    }

    public func installSkill(
        sourceType: String,
        input: String,
        selected: [String] = [],
        agents: [String] = [],
        overwrite: Bool = false
    ) async throws -> GatewayWriteResponse {
        let payload: [String: Any] = [
            "source_type": sourceType,
            "input": input,
            "selected": selected,
            "agents": agents,
            "overwrite": overwrite
        ]
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await send(method: "POST", path: "/api/skills/install", body: body, timeout: 60)
    }

    public func installSkillsZip(
        fileURL: URL,
        selected: [String],
        agents: [String],
        overwrite: Bool
    ) async throws -> Data {
        let boundary = "----LapwingBoundary\(UUID().uuidString.replacingOccurrences(of: "-", with: ""))"
        let fileData = try Data(contentsOf: fileURL)
        var body = Data()
        func appendField(_ name: String, _ value: String) {
            body.append("--\(boundary)\r\n".data(using: .utf8)!)
            body.append("Content-Disposition: form-data; name=\"\(name)\"\r\n\r\n".data(using: .utf8)!)
            body.append("\(value)\r\n".data(using: .utf8)!)
        }
        let selJSON = String(data: (try? JSONSerialization.data(withJSONObject: selected)) ?? Data("[]".utf8), encoding: .utf8) ?? "[]"
        let agJSON = String(data: (try? JSONSerialization.data(withJSONObject: agents)) ?? Data("[]".utf8), encoding: .utf8) ?? "[]"
        appendField("selected", selJSON)
        appendField("agents", agJSON)
        appendField("overwrite", overwrite ? "true" : "false")
        body.append("--\(boundary)\r\n".data(using: .utf8)!)
        body.append("Content-Disposition: form-data; name=\"file\"; filename=\"\(fileURL.lastPathComponent)\"\r\n".data(using: .utf8)!)
        body.append("Content-Type: application/zip\r\n\r\n".data(using: .utf8)!)
        body.append(fileData)
        body.append("\r\n--\(boundary)--\r\n".data(using: .utf8)!)
        return try await requestMultipart(path: "/api/skills/install", boundary: boundary, body: body, timeout: 60)
    }

    public func updateSkill(name: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["name": name])
        return try await send(method: "POST", path: "/api/skills/update", body: body, timeout: 60)
    }

    public func mediaTasks() async throws -> [MediaTask] {
        let data = try await requestData(method: "GET", path: "/api/media-tasks", query: [], body: nil, timeout: 10)
        if let direct = try? JSONDecoder().decode([MediaTask].self, from: data) { return direct }
        struct Wrapper: Codable { let tasks: [MediaTask]?; let items: [MediaTask]? }
        let w = try? JSONDecoder().decode(Wrapper.self, from: data)
        return w?.tasks ?? w?.items ?? []
    }

    public func mediaTask(id: String) async throws -> MediaTask {
        let encoded = id.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? id
        return try await get("/api/playground/tasks/\(encoded)")
    }

    public func transcribeAudio(
        model: String,
        fileURL: URL,
        language: String? = nil
    ) async throws -> Data {
        let boundary = "----LapwingBoundary\(UUID().uuidString.replacingOccurrences(of: "-", with: ""))"
        let fileData = try Data(contentsOf: fileURL)
        var body = Data()
        func appendField(_ name: String, _ value: String) {
            body.append("--\(boundary)\r\n".data(using: .utf8)!)
            body.append("Content-Disposition: form-data; name=\"\(name)\"\r\n\r\n".data(using: .utf8)!)
            body.append("\(value)\r\n".data(using: .utf8)!)
        }
        appendField("model", model)
        if let language, !language.isEmpty { appendField("language", language) }
        body.append("--\(boundary)\r\n".data(using: .utf8)!)
        body.append("Content-Disposition: form-data; name=\"file\"; filename=\"\(fileURL.lastPathComponent)\"\r\n".data(using: .utf8)!)
        body.append("Content-Type: application/octet-stream\r\n\r\n".data(using: .utf8)!)
        body.append(fileData)
        body.append("\r\n--\(boundary)--\r\n".data(using: .utf8)!)
        return try await requestMultipart(path: "/api/playground/audio/transcriptions", boundary: boundary, body: body, timeout: 120)
    }

    public func discoverLocalGCPADC() async throws -> LocalGCPADCInfo {
        try await get("/api/providers/gcp-local-adc")
    }

    public func importLocalGCPADC() async throws -> ImportedGCPADC {
        try await send(method: "POST", path: "/api/providers/gcp-local-adc", body: Data("{}".utf8))
    }

    public func uiSettings() async throws -> UISettingsResponse {
        try await get("/api/ui/settings")
    }

    public func saveUISettings(language: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["language": language])
        return try await send(method: "POST", path: "/api/ui/settings", body: body)
    }

    public func openExternal(url: String) async throws -> GatewayWriteResponse {
        let body = try JSONSerialization.data(withJSONObject: ["url": url])
        return try await send(method: "POST", path: "/api/open-external", body: body)
    }

    private func requestMultipart(path: String, boundary: String, body: Data, timeout: TimeInterval) async throws -> Data {
        guard let url = URL(string: path, relativeTo: baseURL)?.absoluteURL else {
            throw LapwingClientError.invalidResponse("invalid URL path \(path)")
        }
        var request = URLRequest(url: url, timeoutInterval: timeout)
        request.httpMethod = "POST"
        request.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        if let token = readAdminToken() {
            request.setValue(token, forHTTPHeaderField: "X-Lapwing-Token")
        }
        request.httpBody = body
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw LapwingClientError.invalidResponse("non-HTTP response")
        }
        guard (200..<300).contains(http.statusCode) else {
            let message = Self.errorMessage(from: data) ?? "request failed (HTTP \(http.statusCode))"
            throw LapwingClientError.httpStatus(http.statusCode, message)
        }
        return data
    }

    // MARK: - Transport

    private func get<T: Decodable>(_ path: String, query: [URLQueryItem] = []) async throws -> T {
        try await send(method: "GET", path: path, query: query)
    }

    private func send<T: Decodable>(
        method: String,
        path: String,
        query: [URLQueryItem] = [],
        body: Data? = nil,
        timeout: TimeInterval = 15
    ) async throws -> T {
        let data = try await requestData(method: method, path: path, query: query, body: body, timeout: timeout)
        do {
            return try JSONDecoder().decode(T.self, from: data)
        } catch {
            throw LapwingClientError.invalidResponse("\(path): \(error.localizedDescription)")
        }
    }

    private func requestData(
        method: String,
        path: String,
        query: [URLQueryItem],
        body: Data?,
        timeout: TimeInterval
    ) async throws -> Data {
        var components = URLComponents(url: baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)
        if !query.isEmpty { components?.queryItems = query }
        guard let url = components?.url else {
            throw LapwingClientError.invalidResponse("bad URL for \(path)")
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.timeoutInterval = timeout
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
            let message = Self.errorMessage(from: data) ?? "request failed (HTTP \(http.statusCode))"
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
            let txt = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines)
            return txt?.isEmpty == false ? txt : nil
        }
        if let message = object["message"] as? String, !message.isEmpty { return message }
        if let error = object["error"] as? String, !error.isEmpty { return error }
        if let nested = object["error"] as? [String: Any],
           let message = nested["message"] as? String, !message.isEmpty {
            return message
        }
        return nil
    }
}
