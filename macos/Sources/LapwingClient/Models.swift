import Foundation

// Shared Codable models mirroring the Rust daemon JSON responses (`rust/src/api.rs`,
// `rust/src/admin.rs`, `rust/src/metrics.rs`). Optional fields tolerate the
// daemon's `skip_serializing_if` omissions.

public struct HealthResponse: Codable, Equatable, Sendable {
    public let status: String
    public let port: String
    public let listenPort: String?
    public let listenAllowLan: Bool?
    public let pendingRestart: Bool?
    public let hostOs: String?
    public let hostArch: String?
    public let version: String?
    public let channel: String?
    public let paused: Bool?
    public let providers: Int?
    public let models: Int?
    public let routes: Int?

    enum CodingKeys: String, CodingKey {
        case status, port, version, channel, paused, providers, models, routes
        case listenPort = "listen_port"
        case listenAllowLan = "listen_allow_lan"
        case pendingRestart = "pending_restart"
        case hostOs = "host_os"
        case hostArch = "host_arch"
    }
}

public struct ProviderRecord: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
    public let name: String
    public let label: String?
    public let type: String?
    public let source: String?
    public let authType: String?
    public let baseURL: String?
    public let projectID: String?
    public let location: String?
    public let models: [String]?
    public let apiKey: String?

    enum CodingKeys: String, CodingKey {
        case name, label, type, source, location, models
        case authType = "auth_type"
        case baseURL = "base_url"
        case projectID = "project_id"
        case apiKey = "api_key"
    }
}

public struct DeviceConfig: Codable, Equatable, Sendable {
    public let host: String?
    public let port: String?
    public let proxyURL: String?
    public let dbPath: String?
    public let apiKey: String?
    public let defaultModel: String?
    public let activeProviders: [String]?
    public let affinityPolicy: String?
    public let allowLan: Bool?
    public let logRetentionDays: Int?
    public let verboseLogging: Bool?
    public let launchAtLogin: Bool?
    public let minimizeToTray: Bool?
    public let setupCompleted: Bool?
    public let providers: [ProviderRecord]?
    public let routes: [RouteStatus]?

    enum CodingKeys: String, CodingKey {
        case host, port
        case proxyURL = "proxy_url"
        case dbPath = "db_path"
        case apiKey = "api_key"
        case defaultModel = "default_model"
        case activeProviders = "active_providers"
        case affinityPolicy = "affinity_policy"
        case allowLan = "allow_lan"
        case logRetentionDays = "log_retention_days"
        case verboseLogging = "verbose_logging"
        case launchAtLogin = "launch_at_login"
        case minimizeToTray = "minimize_to_tray"
        case setupCompleted = "setup_completed"
        case providers, routes
    }
}

public struct ConfigResponse: Codable, Equatable, Sendable {
    public let config: DeviceConfig
    public let listenPort: String?
    public let listenAllowLan: Bool?
    public let pendingRestart: Bool?
    public let version: String?

    enum CodingKeys: String, CodingKey {
        case config, version
        case listenPort = "listen_port"
        case listenAllowLan = "listen_allow_lan"
        case pendingRestart = "pending_restart"
    }
}

public struct ModelEntry: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let object: String?
    public let type: String?
    public let displayName: String?
    public let created: Int?
    public let ownedBy: String?
    public let providers: [String]?
    public let availableProviders: [String]?
    public let unavailableProviders: [String]?
    public let allProviders: [String]?
    public let root: String?
    public let description: String?
    public let available: Bool?
    public let contextLength: Int?
    public let contextWindow: Int?
    public let maxInputTokens: Int?
    public let inputPricePer1M: Double?
    public let outputPricePer1M: Double?
    public let free: Bool?

    enum CodingKeys: String, CodingKey {
        case id, object, type, created, root, description, available, providers, free, pricing
        case displayName = "display_name"
        case ownedBy = "owned_by"
        case availableProviders = "available_providers"
        case unavailableProviders = "unavailable_providers"
        case allProviders = "all_providers"
        case contextLength = "context_length"
        case contextWindow = "context_window"
        case maxInputTokens = "max_input_tokens"
        case inputPricePer1M = "input_price_per_1m"
        case outputPricePer1M = "output_price_per_1m"
    }

    private enum ExtraKeys: String, CodingKey {
        case pricing
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        object = try c.decodeIfPresent(String.self, forKey: .object)
        type = try c.decodeIfPresent(String.self, forKey: .type)
        displayName = try c.decodeIfPresent(String.self, forKey: .displayName)
        created = try c.decodeIfPresent(Int.self, forKey: .created)
        ownedBy = try c.decodeIfPresent(String.self, forKey: .ownedBy)
        providers = try c.decodeIfPresent([String].self, forKey: .providers)
        availableProviders = try c.decodeIfPresent([String].self, forKey: .availableProviders)
        unavailableProviders = try c.decodeIfPresent([String].self, forKey: .unavailableProviders)
        allProviders = try c.decodeIfPresent([String].self, forKey: .allProviders)
        root = try c.decodeIfPresent(String.self, forKey: .root)
        description = try c.decodeIfPresent(String.self, forKey: .description)
        available = try c.decodeIfPresent(Bool.self, forKey: .available)
        contextLength = try c.decodeIfPresent(Int.self, forKey: .contextLength)
        contextWindow = try c.decodeIfPresent(Int.self, forKey: .contextWindow)
        maxInputTokens = try c.decodeIfPresent(Int.self, forKey: .maxInputTokens)
        inputPricePer1M = try c.decodeIfPresent(Double.self, forKey: .inputPricePer1M)
        outputPricePer1M = try c.decodeIfPresent(Double.self, forKey: .outputPricePer1M)
        free = try c.decodeIfPresent(Bool.self, forKey: .free)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encodeIfPresent(object, forKey: .object)
        try c.encodeIfPresent(type, forKey: .type)
        try c.encodeIfPresent(displayName, forKey: .displayName)
        try c.encodeIfPresent(created, forKey: .created)
        try c.encodeIfPresent(ownedBy, forKey: .ownedBy)
        try c.encodeIfPresent(providers, forKey: .providers)
        try c.encodeIfPresent(availableProviders, forKey: .availableProviders)
        try c.encodeIfPresent(unavailableProviders, forKey: .unavailableProviders)
        try c.encodeIfPresent(allProviders, forKey: .allProviders)
        try c.encodeIfPresent(root, forKey: .root)
        try c.encodeIfPresent(description, forKey: .description)
        try c.encodeIfPresent(available, forKey: .available)
        try c.encodeIfPresent(contextLength, forKey: .contextLength)
        try c.encodeIfPresent(contextWindow, forKey: .contextWindow)
        try c.encodeIfPresent(maxInputTokens, forKey: .maxInputTokens)
        try c.encodeIfPresent(inputPricePer1M, forKey: .inputPricePer1M)
        try c.encodeIfPresent(outputPricePer1M, forKey: .outputPricePer1M)
        try c.encodeIfPresent(free, forKey: .free)
    }
}

public struct ModelsPage: Codable, Equatable, Sendable {
    public let object: String?
    public let data: [ModelEntry]
    public let total: Int
    public let offset: Int
    public let limit: Int
    public let hasMore: Bool
    public let firstID: String?
    public let lastID: String?

    enum CodingKeys: String, CodingKey {
        case object, data, total, offset, limit
        case hasMore = "has_more"
        case firstID = "first_id"
        case lastID = "last_id"
    }
}

public struct RouteTargetStatus: Codable, Equatable, Sendable {
    public let provider: String?
    public let model: String
    public let route: String?
    public let enabled: Bool?
    public let available: Bool?
    public let matchedProviders: [String]?
    public let reason: String?
    public let latencyMS: Int?

    enum CodingKeys: String, CodingKey {
        case provider, model, route, enabled, available, reason
        case matchedProviders = "matched_providers"
        case latencyMS = "latency_ms"
    }
}

public struct RouteStatus: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let description: String?
    public let strategy: String?
    public let enabled: Bool?
    public let builtin: Bool?
    public let overridesModel: Bool?
    public let available: Bool?
    public let allFrozen: Bool?
    public let frozenRemainingMS: Int?
    public let availableTargets: Int?
    public let enabledTargets: Int?
    public let totalTargets: Int?
    public let contextLength: Int?
    public let modality: String?
    public let modalities: [String]?
    public let targets: [RouteTargetStatus]?

    enum CodingKeys: String, CodingKey {
        case id, description, strategy, enabled, builtin, available, modality, modalities, targets
        case overridesModel = "overrides_model"
        case allFrozen = "all_frozen"
        case frozenRemainingMS = "frozen_remaining_ms"
        case availableTargets = "available_targets"
        case enabledTargets = "enabled_targets"
        case totalTargets = "total_targets"
        case contextLength = "context_length"
    }
}

public struct RoutesResponse: Codable, Equatable, Sendable {
    public let routes: [RouteStatus]
    public let mediaPools: MediaPools?
    public let frozenProviders: [String]?

    enum CodingKeys: String, CodingKey {
        case routes
        case mediaPools = "media_pools"
        case frozenProviders = "frozen_providers"
    }
}

public struct MediaPools: Codable, Equatable, Sendable {
    public let image: MediaPool?
    public let audioTTS: MediaPool?
    public let audioSTT: MediaPool?
    public let music: MediaPool?
    public let video: MediaPool?

    enum CodingKeys: String, CodingKey {
        case image, music, video
        case audioTTS = "audio_tts"
        case audioSTT = "audio_stt"
    }
}

public struct MediaPool: Codable, Equatable, Sendable {
    public let modality: String?
    public let endpoint: String?
    public let availableModels: Int?
    public let poolProviders: Int?
}

public struct StatsResponse: Codable, Equatable, Sendable {
    public let totalRequests: Int?
    public let totalTokens: Int?
    public let requestsToday: Int?
    public let tokensToday: Int?
    public let cachedTokens: Int?
    public let cacheHits: Int?
    public let cacheHitRate: Double?
    public let avgLatencyMS: Int?
    public let successRate: Double?
    public let paused: Bool?
    public let frozenProviders: [String]?
    public let avgDurationMS: Int?
    public let upstreamCount: Int?
    public let availableModels: Int?
    public let availableProviderModelPairs: Int?
    public let uniqueAvailableModels: Int?

    enum CodingKeys: String, CodingKey {
        case paused
        case totalRequests = "total_requests"
        case totalTokens = "total_tokens"
        case requestsToday = "requests_today"
        case tokensToday = "tokens_today"
        case cachedTokens = "cached_tokens"
        case cacheHits = "cache_hits"
        case cacheHitRate = "cache_hit_rate"
        case avgLatencyMS = "avg_latency_ms"
        case successRate = "success_rate"
        case frozenProviders = "frozen_providers"
        case avgDurationMS = "avg_duration_ms"
        case upstreamCount = "upstream_count"
        case availableModels = "available_models"
        case availableProviderModelPairs = "available_provider_model_pairs"
        case uniqueAvailableModels = "unique_available_models"
    }
}

public struct AttemptRecord: Codable, Equatable, Sendable {
    public let provider: String?
    public let model: String?
    public let statusCode: Int?
    public let success: Bool?
    public let error: String?
    public let durationMS: Int?
}

public struct RequestMetric: Codable, Equatable, Sendable, Identifiable {
    public let id: Int
    public let timestamp: String?
    public let date: String?
    public let hour: String?
    public let client: String?
    public let requestedModel: String?
    public let provider: String?
    public let model: String?
    public let promptTokens: Int?
    public let completionTokens: Int?
    public let reasoningTokens: Int?
    public let totalTokens: Int?
    public let cachedTokens: Int?
    public let cacheHit: Bool?
    public let durationMS: Int?
    public let ttftMS: Int?
    public let outputTPS: Double?
    public let statusCode: Int?
    public let source: String?
    public let success: Bool?
    public let errorMsg: String?
    public let attempts: [AttemptRecord]?
    public let modality: String?

    enum CodingKeys: String, CodingKey {
        case id, timestamp, date, hour, client, provider, model, success, attempts, modality
        case requestedModel = "requested_model"
        case promptTokens = "prompt_tokens"
        case completionTokens = "completion_tokens"
        case reasoningTokens = "reasoning_tokens"
        case totalTokens = "total_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHit = "cache_hit"
        case durationMS = "duration_ms"
        case ttftMS = "ttft_ms"
        case outputTPS = "output_tps"
        case statusCode = "status_code"
        case source = "source"
        case errorMsg = "error_msg"
    }
}

public struct LogsResponse: Codable, Equatable, Sendable {
    public let total: Int
    public let page: Int
    public let pageSize: Int
    public let items: [RequestMetric]

    enum CodingKeys: String, CodingKey {
        case total, page, items
        case pageSize = "page_size"
    }
}

public struct ChartPoint: Codable, Equatable, Sendable {
    public let promptTokens: Int?
    public let failedCalls: Int?
    public let durationSumMS: Int?
    public let timedCalls: Int?
    public let label: String?
    public let totalCalls: Int?
    public let totalTokens: Int?
    public let cachedTokens: Int?
    public let avgLatencyMS: Int?
    public let byProvider: [String: Int]?
    public let byModel: [String: Int]?

    enum CodingKeys: String, CodingKey {
        case label
        case promptTokens = "prompt_tokens"
        case failedCalls = "failed_calls"
        case durationSumMS = "duration_sum_ms"
        case timedCalls = "timed_calls"
        case totalCalls = "total_calls"
        case totalTokens = "total_tokens"
        case cachedTokens = "cached_tokens"
        case avgLatencyMS = "avg_latency_ms"
        case byProvider = "by_provider"
        case byModel = "by_model"
    }
}

public struct ChartData: Codable, Equatable, Sendable {
    public let range: String?
    public let points: [ChartPoint]
    public let allProviders: [String]?
    public let allModels: [String]?

    enum CodingKeys: String, CodingKey {
        case range, points
        case allProviders = "all_providers"
        case allModels = "all_models"
    }
}

public struct BackupPreviewProvider: Codable, Equatable, Sendable {
    public let name: String
    public let label: String?
    public let type: String?
    public let modelsCount: Int?
    public let hasSecret: Bool?

    enum CodingKeys: String, CodingKey {
        case name, label, type
        case modelsCount = "models_count"
        case hasSecret = "has_secret"
    }
}

public struct BackupPreview: Codable, Equatable, Sendable {
    public let valid: Bool
    public let encrypted: Bool?
    public let includeSecrets: Bool?
    public let createdAt: String?
    public let providerCount: Int?
    public let mcpServerCount: Int?
    public let defaultModel: String?
    public let activeProviders: [String]?
    public let providers: [BackupPreviewProvider]?

    enum CodingKeys: String, CodingKey {
        case valid, encrypted, providers
        case includeSecrets = "include_secrets"
        case createdAt = "created_at"
        case providerCount = "provider_count"
        case mcpServerCount = "mcp_server_count"
        case defaultModel = "default_model"
        case activeProviders = "active_providers"
    }
}

public struct BackupExportResponse: Codable, Equatable, Sendable {
    public let filename: String
    public let content: String
    public let encrypted: Bool?
    public let includeSecrets: Bool?
    public let providerCount: Int?
    public let mcpServerCount: Int?

    enum CodingKeys: String, CodingKey {
        case filename, content, encrypted
        case includeSecrets = "include_secrets"
        case providerCount = "provider_count"
        case mcpServerCount = "mcp_server_count"
    }
}
