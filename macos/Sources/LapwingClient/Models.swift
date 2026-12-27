import Foundation

// Shared Codable models mirroring the Go & Rust daemon JSON contracts
// (`web/src/api/index.ts`, `rust/src/api.rs`, `rust/src/admin.rs`).
// Fields are tolerant of omissions / nulls so a single optional server field
// never collapses an entire dashboard view.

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
    public let commit: String?
    public let buildTime: String?
    public let appMode: String?
    public let paused: Bool?
    public let providers: Int?
    public let models: Int?
    public let routes: Int?

    enum CodingKeys: String, CodingKey {
        case status, port, version, channel, commit, paused, providers, models, routes
        case listenPort = "listen_port"
        case listenAllowLan = "listen_allow_lan"
        case pendingRestart = "pending_restart"
        case hostOs = "host_os"
        case hostArch = "host_arch"
        case buildTime = "build_time"
        case appMode = "app_mode"
    }
}

public struct FrozenProviderStatus: Codable, Equatable, Sendable, Identifiable {
    public var id: String { provider }
    public let provider: String
    public let label: String?
    public let remainingMS: Int64
    public let untilUnixMS: Int64?
    public let reason: String?
    public let level: Int?

    enum CodingKeys: String, CodingKey {
        case provider, label, reason, level
        case remainingMS = "remaining_ms"
        case untilUnixMS = "until_unix_ms"
    }

    public init(provider: String, label: String? = nil, remainingMS: Int64 = 0, untilUnixMS: Int64? = nil, reason: String? = nil, level: Int? = nil) {
        self.provider = provider
        self.label = label
        self.remainingMS = remainingMS
        self.untilUnixMS = untilUnixMS
        self.reason = reason
        self.level = level
    }

    public init(from decoder: Decoder) throws {
        // Tolerate legacy string arrays if ever received from an older daemon.
        if let single = try? decoder.singleValueContainer(),
           let name = try? single.decode(String.self) {
            self.init(provider: name)
            return
        }
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            provider: try c.decode(String.self, forKey: .provider),
            label: try c.decodeIfPresent(String.self, forKey: .label),
            remainingMS: (try? c.decodeIfPresent(Int64.self, forKey: .remainingMS)) ?? 0,
            untilUnixMS: try? c.decodeIfPresent(Int64.self, forKey: .untilUnixMS),
            reason: try c.decodeIfPresent(String.self, forKey: .reason),
            level: try? c.decodeIfPresent(Int.self, forKey: .level)
        )
    }
}

public struct ModelHealth: Codable, Equatable, Sendable {
    public var available: Bool
    public var disabled: Bool?
    public var latencyMS: Int?
    public var error: String?
    public var updatedAt: Int64?

    enum CodingKeys: String, CodingKey {
        case available, disabled, error
        case latencyMS = "latency_ms"
        case updatedAt = "updated_at"
    }

    public init(available: Bool = false, disabled: Bool? = nil, latencyMS: Int? = nil, error: String? = nil, updatedAt: Int64? = nil) {
        self.available = available
        self.disabled = disabled
        self.latencyMS = latencyMS
        self.error = error
        self.updatedAt = updatedAt
    }
}

public struct QuotaSpec: Codable, Equatable, Sendable {
    public var quotaType: String?
    public var scope: String?
    public var poolKey: String?
    public var rpm: Int?
    public var rpd: Int?
    public var tpm: Int?
    public var tpd: Int?
    public var maxInputTokens: Int?
    public var maxOutputTokens: Int?
    public var resetTz: String?

    enum CodingKeys: String, CodingKey {
        case scope, rpm, rpd, tpm, tpd
        case quotaType = "quota_type"
        case poolKey = "pool_key"
        case maxInputTokens = "max_input_tokens"
        case maxOutputTokens = "max_output_tokens"
        case resetTz = "reset_tz"
    }

    public init() {}
}

public struct ModelPrice: Codable, Equatable, Sendable {
    public var inputPer1M: Double?
    public var outputPer1M: Double?
    public var currency: String?

    enum CodingKeys: String, CodingKey {
        case currency
        case inputPer1M = "input_per_1m"
        case outputPer1M = "output_per_1m"
    }

    public init(inputPer1M: Double? = nil, outputPer1M: Double? = nil, currency: String? = "USD") {
        self.inputPer1M = inputPer1M
        self.outputPer1M = outputPer1M
        self.currency = currency
    }
}

public struct ProviderQuotaUsage: Codable, Equatable, Sendable, Identifiable {
    public var id: String { "\(provider)::\(model ?? "")" }
    public let provider: String
    public let model: String?
    public let mode: String?
    public let rpmUsed: Int?
    public let rpmLimit: Int?
    public let rpdUsed: Int?
    public let rpdLimit: Int?
    public let tpmUsed: Int?
    public let tpmLimit: Int?
    public let tpdUsed: Int?
    public let tpdLimit: Int?
    public let rpmResetMS: Int64?
    public let dailyResetMS: Int64?

    enum CodingKeys: String, CodingKey {
        case provider, model, mode
        case rpmUsed = "rpm_used"
        case rpmLimit = "rpm_limit"
        case rpdUsed = "rpd_used"
        case rpdLimit = "rpd_limit"
        case tpmUsed = "tpm_used"
        case tpmLimit = "tpm_limit"
        case tpdUsed = "tpd_used"
        case tpdLimit = "tpd_limit"
        case rpmResetMS = "rpm_reset_ms"
        case dailyResetMS = "daily_reset_ms"
    }
}

public struct ProviderRecord: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
    public var name: String
    public var label: String?
    public var type: String?
    public var source: String?
    public var authType: String?
    public var baseURL: String?
    public var projectID: String?
    public var location: String?
    public var apiKey: String?
    public var credentialsJSON: String?
    public var models: [String]?
    public var modelStatus: [String: ModelHealth]?
    public var modelsFetchedAt: Int64?
    public var quotaSpec: QuotaSpec?
    public var modelQuotas: [String: QuotaSpec]?
    public var quotaMode: String?
    public var modelPricing: [String: ModelPrice]?
    public var modelContext: [String: Int]?
    public var modelFree: [String: Bool]?
    public var free: Bool?
    public var customHeaders: [String: String]?
    public var customBody: [String: AnyCodable]?
    public var apiKeyExpiresAt: String?
    public var paygAmount: Double?
    public var monthlyAmount: Double?

    enum CodingKeys: String, CodingKey {
        case name, label, type, source, location, models, free
        case authType = "auth_type"
        case baseURL = "base_url"
        case projectID = "project_id"
        case apiKey = "api_key"
        case credentialsJSON = "credentials_json"
        case modelStatus = "model_status"
        case modelsFetchedAt = "models_fetched_at"
        case quotaSpec = "quota_spec"
        case modelQuotas = "model_quotas"
        case quotaMode = "quota_mode"
        case modelPricing = "model_pricing"
        case modelContext = "model_context"
        case modelFree = "model_free"
        case customHeaders = "custom_headers"
        case customBody = "custom_body"
        case apiKeyExpiresAt = "api_key_expires_at"
        case paygAmount = "payg_amount"
        case monthlyAmount = "monthly_amount"
    }

    public init(
        name: String = "",
        label: String? = nil,
        type: String? = "openai",
        source: String? = "manual",
        authType: String? = "api_key",
        baseURL: String? = "",
        projectID: String? = nil,
        location: String? = nil,
        apiKey: String? = "",
        credentialsJSON: String? = nil,
        models: [String]? = [],
        modelStatus: [String: ModelHealth]? = nil,
        modelsFetchedAt: Int64? = nil,
        quotaSpec: QuotaSpec? = nil,
        modelQuotas: [String: QuotaSpec]? = nil,
        quotaMode: String? = "provider",
        modelPricing: [String: ModelPrice]? = nil,
        modelContext: [String: Int]? = nil,
        modelFree: [String: Bool]? = nil,
        free: Bool? = nil,
        customHeaders: [String: String]? = nil,
        customBody: [String: AnyCodable]? = nil,
        apiKeyExpiresAt: String? = nil,
        paygAmount: Double? = nil,
        monthlyAmount: Double? = nil
    ) {
        self.name = name
        self.label = label
        self.type = type
        self.source = source
        self.authType = authType
        self.baseURL = baseURL
        self.projectID = projectID
        self.location = location
        self.apiKey = apiKey
        self.credentialsJSON = credentialsJSON
        self.models = models
        self.modelStatus = modelStatus
        self.modelsFetchedAt = modelsFetchedAt
        self.quotaSpec = quotaSpec
        self.modelQuotas = modelQuotas
        self.quotaMode = quotaMode
        self.modelPricing = modelPricing
        self.modelContext = modelContext
        self.modelFree = modelFree
        self.free = free
        self.customHeaders = customHeaders
        self.customBody = customBody
        self.apiKeyExpiresAt = apiKeyExpiresAt
        self.paygAmount = paygAmount
        self.monthlyAmount = monthlyAmount
    }
}

public struct RouteException: Codable, Equatable, Sendable {
    public var provider: String?
    public var model: String?

    public init(provider: String? = nil, model: String? = nil) {
        self.provider = provider
        self.model = model
    }
}

public struct RouteTargetConfig: Codable, Equatable, Sendable {
    public var provider: String?
    public var model: String?
    public var route: String?
    public var freeMode: String?
    public var enabled: Bool?
    public var exceptions: [RouteException]?

    enum CodingKeys: String, CodingKey {
        case provider, model, route, enabled, exceptions
        case freeMode = "free_mode"
    }

    public init(provider: String? = nil, model: String? = nil, route: String? = nil, freeMode: String? = nil, enabled: Bool? = true, exceptions: [RouteException]? = nil) {
        self.provider = provider
        self.model = model
        self.route = route
        self.freeMode = freeMode
        self.enabled = enabled
        self.exceptions = exceptions
    }
}

public struct RouteConfig: Codable, Equatable, Sendable, Identifiable {
    public var id: String
    public var description: String?
    public var strategy: String?
    public var enabled: Bool?
    public var minContext: Int?
    public var targets: [RouteTargetConfig]?

    enum CodingKeys: String, CodingKey {
        case id, description, strategy, enabled, targets
        case minContext = "min_context"
    }

    public init(id: String, description: String? = nil, strategy: String? = "priority", enabled: Bool? = true, minContext: Int? = nil, targets: [RouteTargetConfig]? = []) {
        self.id = id
        self.description = description
        self.strategy = strategy
        self.enabled = enabled
        self.minContext = minContext
        self.targets = targets
    }
}

public struct DeviceConfig: Codable, Equatable, Sendable {
    public var host: String?
    public var port: String?
    public var proxyURL: String?
    public var dbPath: String?
    public var apiKey: String?
    public var defaultModel: String?
    public var fallbackModel: String?
    public var activeProviders: [String]?
    public var affinityPolicy: String?
    public var autoFallback: Bool?
    public var allowLan: Bool?
    public var logRetentionDays: Int?
    public var verboseLogging: Bool?
    public var launchAtLogin: Bool?
    public var minimizeToTray: Bool?
    public var setupCompleted: Bool?
    public var providers: [ProviderRecord]?
    public var routes: [RouteConfig]?

    enum CodingKeys: String, CodingKey {
        case host, port, providers, routes
        case proxyURL = "proxy_url"
        case dbPath = "db_path"
        case apiKey = "api_key"
        case defaultModel = "default_model"
        case fallbackModel = "fallback_model"
        case activeProviders = "active_providers"
        case affinityPolicy = "affinity_policy"
        case autoFallback = "auto_fallback"
        case allowLan = "allow_lan"
        case logRetentionDays = "log_retention_days"
        case verboseLogging = "verbose_logging"
        case launchAtLogin = "launch_at_login"
        case minimizeToTray = "minimize_to_tray"
        case setupCompleted = "setup_completed"
    }
}

public struct LANInfo: Codable, Equatable, Sendable {
    public let allowLan: Bool?
    public let localIP: String?
    public let port: String?
    public let lanURL: String?

    enum CodingKeys: String, CodingKey {
        case port
        case allowLan = "allow_lan"
        case localIP = "local_ip"
        case lanURL = "lan_url"
    }
}

public struct ConfigResponse: Codable, Equatable, Sendable {
    public let config: DeviceConfig
    public let lan: LANInfo?
    public let listenPort: String?
    public let listenAllowLan: Bool?
    public let pendingRestart: Bool?
    public let hostOs: String?
    public let hostArch: String?
    public let version: String?

    enum CodingKeys: String, CodingKey {
        case config, lan, version
        case listenPort = "listen_port"
        case listenAllowLan = "listen_allow_lan"
        case pendingRestart = "pending_restart"
        case hostOs = "host_os"
        case hostArch = "host_arch"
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
    public let latencyMS: Int?
    public let contextLength: Int?
    public let contextWindow: Int?
    public let maxInputTokens: Int?
    public let inputPricePer1M: Double?
    public let outputPricePer1M: Double?
    public let free: Bool?
    public let isAuto: Bool?
    public let isRoute: Bool?
    public let routeStrategy: String?
    public let overridesModel: Bool?
    public let modality: String?
    public let modalities: [String]?

    enum CodingKeys: String, CodingKey {
        case id, object, type, created, root, description, available, providers, free, modality, modalities
        case displayName = "display_name"
        case ownedBy = "owned_by"
        case availableProviders = "available_providers"
        case unavailableProviders = "unavailable_providers"
        case allProviders = "all_providers"
        case latencyMS = "latency_ms"
        case contextLength = "context_length"
        case contextWindow = "context_window"
        case maxInputTokens = "max_input_tokens"
        case inputPricePer1M = "input_price_per_1m"
        case outputPricePer1M = "output_price_per_1m"
        case isAuto = "is_auto"
        case isRoute = "is_route"
        case routeStrategy = "route_strategy"
        case overridesModel = "overrides_model"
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

public struct ModelScoreEntry: Codable, Equatable, Sendable {
    public let name: String?
    public let aaIntelligence: Double?
    public let aaCoding: Double?
    public let aaAgentic: Double?
    public let aaEngineering: Double?
    public let aaSpeed: Double?
    public let aaTTFT: Double?
    public let tier: String?
    public let categories: [String]?
    public let context: Int?
    public let free: Bool?

    enum CodingKeys: String, CodingKey {
        case name, tier, categories, context, free
        case aaIntelligence = "aa_intelligence"
        case aaCoding = "aa_coding"
        case aaAgentic = "aa_agentic"
        case aaEngineering = "aa_engineering"
        case aaSpeed = "aa_speed"
        case aaTTFT = "aa_ttft"
    }
}

public struct ModelScoresResponse: Codable, Equatable, Sendable {
    public let version: String?
    public let source: String?
    public let modelCount: Int?
    public let scores: [String: ModelScoreEntry]

    enum CodingKeys: String, CodingKey {
        case version, source, scores
        case modelCount = "model_count"
    }
}

public struct RouteTargetStatus: Codable, Equatable, Sendable {
    public let provider: String?
    public let model: String? // Optional: nested route targets omit `model`.
    public let route: String?
    public let freeMode: String?
    public let enabled: Bool?
    public let exceptions: [RouteException]?
    public let available: Bool?
    public let matchedProviders: [String]?
    public let reason: String?
    public let latencyMS: Int?
    public let frozen: Bool?
    public let frozenRemainingMS: Int64?
    public let frozenUntilUnixMS: Int64?
    public let frozenReason: String?

    enum CodingKeys: String, CodingKey {
        case provider, model, route, enabled, exceptions, available, reason, frozen
        case freeMode = "free_mode"
        case matchedProviders = "matched_providers"
        case latencyMS = "latency_ms"
        case frozenRemainingMS = "frozen_remaining_ms"
        case frozenUntilUnixMS = "frozen_until_unix_ms"
        case frozenReason = "frozen_reason"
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
    public let frozenRemainingMS: Int64?
    public let availableTargets: Int?
    public let enabledTargets: Int?
    public let totalTargets: Int?
    public let poolProviders: Int?
    public let poolModels: Int?
    public let contextLength: Int?
    public let minContext: Int?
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
        case poolProviders = "pool_providers"
        case poolModels = "pool_models"
        case contextLength = "context_length"
        case minContext = "min_context"
    }
}

public struct RoutesResponse: Codable, Equatable, Sendable {
    public let routes: [RouteStatus]
    public let mediaPools: MediaPools?
    public let frozenProviders: [FrozenProviderStatus]?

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

    enum CodingKeys: String, CodingKey {
        case modality, endpoint
        case availableModels = "available_models"
        case poolProviders = "pool_providers"
    }
}

public struct SetupActivity: Codable, Equatable, Sendable {
    public let playgroundSucceeded: Bool?
    public let clientSucceeded: Bool?

    enum CodingKeys: String, CodingKey {
        case playgroundSucceeded = "playground_succeeded"
        case clientSucceeded = "client_succeeded"
    }
}

public struct ProviderHealthSummary: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
    public let name: String
    public let type: String?
    public let active: Bool?
    public let status: String?
    public let totalCalls: Int?
    public let successCalls: Int?
    public let successRate: Double?
    public let avgLatencyMS: Int?
    public let lastLatencyMS: Int?
    public let lastCheck: String?
    public let lastError: String?
    public let frozen: Bool?
    public let frozenRemainingMS: Int64?
    public let frozenReason: String?

    enum CodingKeys: String, CodingKey {
        case name, type, active, status, frozen
        case totalCalls = "total_calls"
        case successCalls = "success_calls"
        case successRate = "success_rate"
        case avgLatencyMS = "avg_latency_ms"
        case lastLatencyMS = "last_latency_ms"
        case lastCheck = "last_check"
        case lastError = "last_error"
        case frozenRemainingMS = "frozen_remaining_ms"
        case frozenReason = "frozen_reason"
    }
}

public struct StatsResponse: Codable, Equatable, Sendable {
    public let gatewayRequests: Int?
    public let setupActivity: SetupActivity?
    public let totalRequests: Int?
    public let totalTokens: Int?
    public let requestsToday: Int?
    public let tokensToday: Int?
    public let promptTokensToday: Int?
    public let cachedTokensToday: Int?
    public let cachedTokens: Int?
    public let reasoningTokens: Int?
    public let cacheHits: Int?
    public let cacheHitRate: Double?
    public let avgLatencyMS: Int?
    public let successRate: Double? // Already 0..100 percentage in Go & Rust!
    public let paused: Bool?
    public let providers: [ProviderHealthSummary]?
    public let frozenProviders: [FrozenProviderStatus]?
    public let quotaUsage: [ProviderQuotaUsage]?
    public let avgDurationMS: Int?
    public let upstreamCount: Int?
    public let availableModels: Int?
    public let availableProviderModelPairs: Int?
    public let uniqueAvailableModels: Int?

    enum CodingKeys: String, CodingKey {
        case paused, providers
        case gatewayRequests = "gateway_requests"
        case setupActivity = "setup_activity"
        case totalRequests = "total_requests"
        case totalTokens = "total_tokens"
        case requestsToday = "requests_today"
        case tokensToday = "tokens_today"
        case promptTokensToday = "prompt_tokens_today"
        case cachedTokensToday = "cached_tokens_today"
        case cachedTokens = "cached_tokens"
        case reasoningTokens = "reasoning_tokens"
        case cacheHits = "cache_hits"
        case cacheHitRate = "cache_hit_rate"
        case avgLatencyMS = "avg_latency_ms"
        case successRate = "success_rate"
        case frozenProviders = "frozen_providers"
        case quotaUsage = "quota_usage"
        case avgDurationMS = "avg_duration_ms"
        case upstreamCount = "upstream_count"
        case availableModels = "available_models"
        case availableProviderModelPairs = "available_provider_model_pairs"
        case uniqueAvailableModels = "unique_available_models"
    }
}

public struct AttemptRecord: Codable, Equatable, Sendable {
    public let ordinal: Int?
    public let provider: String?
    public let model: String?
    public let outcome: String?
    public let statusCode: Int?
    public let success: Bool?
    public let error: String?
    public let errorSummary: String?
    public let durationMS: Int?

    enum CodingKeys: String, CodingKey {
        case ordinal, provider, model, outcome, success, error
        case statusCode = "status_code"
        case errorSummary = "error_summary"
        case durationMS = "duration_ms"
    }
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
    public let uncachedInputTokens: Int?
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
    public let mediaCount: Int?
    public let taskID: String?

    enum CodingKeys: String, CodingKey {
        case id, timestamp, date, hour, client, provider, model, success, attempts, modality, source
        case requestedModel = "requested_model"
        case promptTokens = "prompt_tokens"
        case uncachedInputTokens = "uncached_input_tokens"
        case completionTokens = "completion_tokens"
        case reasoningTokens = "reasoning_tokens"
        case totalTokens = "total_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHit = "cache_hit"
        case durationMS = "duration_ms"
        case ttftMS = "ttft_ms"
        case outputTPS = "output_tps"
        case statusCode = "status_code"
        case errorMsg = "error_msg"
        case mediaCount = "media_count"
        case taskID = "task_id"
    }
}

public struct LogsResponse: Codable, Equatable, Sendable {
    public let total: Int
    public let page: Int
    public let pageSize: Int
    public let items: [RequestMetric]
    public let clients: [String]?

    enum CodingKeys: String, CodingKey {
        case total, page, items, clients
        case pageSize = "page_size"
    }
}

public struct UsageSummary: Codable, Equatable, Sendable {
    public let totalRequests: Int?
    public let successRequests: Int?
    public let successRate: Double?
    public let totalTokens: Int?
    public let promptTokens: Int?
    public let uncachedInputTokens: Int?
    public let completionTokens: Int?
    public let cachedTokens: Int?
    public let reasoningTokens: Int?
    public let cacheHitRate: Double?
    public let avgTPS: Double?
    public let avgTTFTMS: Double?

    enum CodingKeys: String, CodingKey {
        case totalRequests = "total_requests"
        case successRequests = "success_requests"
        case successRate = "success_rate"
        case totalTokens = "total_tokens"
        case promptTokens = "prompt_tokens"
        case uncachedInputTokens = "uncached_input_tokens"
        case completionTokens = "completion_tokens"
        case cachedTokens = "cached_tokens"
        case reasoningTokens = "reasoning_tokens"
        case cacheHitRate = "cache_hit_rate"
        case avgTPS = "avg_tps"
        case avgTTFTMS = "avg_ttft_ms"
    }
}

public struct UsageSeriesPoint: Codable, Equatable, Sendable, Identifiable {
    public var id: String { label }
    public let label: String
    public let requests: Int?
    public let successRequests: Int?
    public let successRate: Double?
    public let tokens: Int?
    public let promptTokens: Int?
    public let cachedTokens: Int?
    public let cacheHitRate: Double?

    enum CodingKeys: String, CodingKey {
        case label, requests, tokens
        case successRequests = "success_requests"
        case successRate = "success_rate"
        case promptTokens = "prompt_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHitRate = "cache_hit_rate"
    }
}

public struct ClientUsageStat: Codable, Equatable, Sendable, Identifiable {
    public var id: String { client }
    public let client: String
    public let requests: Int?
    public let successRequests: Int?
    public let successRate: Double?
    public let totalTokens: Int?
    public let promptTokens: Int?
    public let cachedTokens: Int?
    public let cacheHitRate: Double?
    public let avgTPS: Double?
    public let avgTTFTMS: Double?

    enum CodingKeys: String, CodingKey {
        case client, requests
        case successRequests = "success_requests"
        case successRate = "success_rate"
        case totalTokens = "total_tokens"
        case promptTokens = "prompt_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHitRate = "cache_hit_rate"
        case avgTPS = "avg_tps"
        case avgTTFTMS = "avg_ttft_ms"
    }
}

public struct ProviderUsageStat: Codable, Equatable, Sendable, Identifiable {
    public var id: String { provider }
    public let provider: String
    public let requests: Int?
    public let successRequests: Int?
    public let successRate: Double?
    public let totalTokens: Int?
    public let promptTokens: Int?
    public let cachedTokens: Int?
    public let cacheHitRate: Double?
    public let avgTPS: Double?
    public let avgTTFTMS: Double?

    enum CodingKeys: String, CodingKey {
        case provider, requests
        case successRequests = "success_requests"
        case successRate = "success_rate"
        case totalTokens = "total_tokens"
        case promptTokens = "prompt_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHitRate = "cache_hit_rate"
        case avgTPS = "avg_tps"
        case avgTTFTMS = "avg_ttft_ms"
    }
}

public struct ModelUsageStat: Codable, Equatable, Sendable, Identifiable {
    public var id: String { model }
    public let model: String
    public let requests: Int?
    public let successRequests: Int?
    public let successRate: Double?
    public let totalTokens: Int?
    public let promptTokens: Int?
    public let cachedTokens: Int?
    public let cacheHitRate: Double?
    public let avgTPS: Double?
    public let avgTTFTMS: Double?

    enum CodingKeys: String, CodingKey {
        case model, requests
        case successRequests = "success_requests"
        case successRate = "success_rate"
        case totalTokens = "total_tokens"
        case promptTokens = "prompt_tokens"
        case cachedTokens = "cached_tokens"
        case cacheHitRate = "cache_hit_rate"
        case avgTPS = "avg_tps"
        case avgTTFTMS = "avg_ttft_ms"
    }
}

public struct LogsAnalyticsFilters: Codable, Equatable, Sendable {
    public let clients: [String]?
    public let providers: [String]?
    public let models: [String]?
    public let statusCodes: [Int]?

    enum CodingKeys: String, CodingKey {
        case clients, providers, models
        case statusCodes = "status_codes"
    }
}

public struct LogsAnalyticsResponse: Codable, Equatable, Sendable {
    public let summary: UsageSummary?
    public let series: [UsageSeriesPoint]?
    public let clients: [ClientUsageStat]?
    public let providers: [ProviderUsageStat]?
    public let models: [ModelUsageStat]?
    public let filters: LogsAnalyticsFilters?
}

public struct ChartPoint: Codable, Equatable, Sendable, Identifiable {
    public var id: String { label ?? time ?? UUID().uuidString }
    public let promptTokens: Int?
    public let failedCalls: Int?
    public let durationSumMS: Int?
    public let timedCalls: Int?
    public let label: String?
    public let time: String?
    public let requests: Int?
    public let tokens: Int?
    public let totalCalls: Int?
    public let totalTokens: Int?
    public let cachedTokens: Int?
    public let avgLatencyMS: Int?

    enum CodingKeys: String, CodingKey {
        case label, time, requests, tokens
        case promptTokens = "prompt_tokens"
        case failedCalls = "failed_calls"
        case durationSumMS = "duration_sum_ms"
        case timedCalls = "timed_calls"
        case totalCalls = "total_calls"
        case totalTokens = "total_tokens"
        case cachedTokens = "cached_tokens"
        case avgLatencyMS = "avg_latency_ms"
    }
}

public struct ChartData: Codable, Equatable, Sendable {
    public let range: String?
    public let points: [ChartPoint]?
    public let allProviders: [String]?
    public let allModels: [String]?

    enum CodingKeys: String, CodingKey {
        case range, points
        case allProviders = "all_providers"
        case allModels = "all_models"
    }
}

public struct BackupPreviewProvider: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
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
    public let defaultModel: String?
    public let activeProviders: [String]?
    public let providers: [BackupPreviewProvider]?

    enum CodingKeys: String, CodingKey {
        case valid, encrypted, providers
        case includeSecrets = "include_secrets"
        case createdAt = "created_at"
        case providerCount = "provider_count"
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

    enum CodingKeys: String, CodingKey {
        case filename, content, encrypted
        case includeSecrets = "include_secrets"
        case providerCount = "provider_count"
    }
}

public struct ProtocolCheckItem: Codable, Equatable, Sendable, Identifiable {
    public var id: String { protocolName }
    public let protocolName: String
    public let label: String?
    public let endpoint: String?
    public let ok: Bool?
    public let statusCode: Int?
    public let latencyMS: Int?
    public let provider: String?
    public let resolvedModel: String?
    public let inputTokens: Int?
    public let outputTokens: Int?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case label, endpoint, ok, provider, error
        case protocolName = "protocol"
        case statusCode = "status_code"
        case latencyMS = "latency_ms"
        case resolvedModel = "resolved_model"
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
    }
}

public struct ProtocolCheckResponse: Codable, Equatable, Sendable {
    public let ok: Bool?
    public let passed: Int?
    public let total: Int?
    public let model: String?
    public let paused: Bool?
    public let authEnabled: Bool?
    public let totalTokens: Int?
    public let durationMS: Int?
    public let results: [ProtocolCheckItem]?

    enum CodingKeys: String, CodingKey {
        case ok, passed, total, model, paused, results
        case authEnabled = "auth_enabled"
        case totalTokens = "total_tokens"
        case durationMS = "duration_ms"
    }
}

public struct TestProbeResponse: Codable, Equatable, Sendable {
    public let status: String?
    public let provider: String?
    public let model: String?
    public let latencyMS: Int?
    public let error: String?
    public let updatedAt: Int64?
    public let providerDisabled: Bool?

    enum CodingKeys: String, CodingKey {
        case status, provider, model, error
        case latencyMS = "latency_ms"
        case updatedAt = "updated_at"
        case providerDisabled = "provider_disabled"
    }
}

public struct FetchModelsResponse: Codable, Equatable, Sendable {
    public let models: [String]?
    public let count: Int?
    public let fetchedAt: Int64?

    enum CodingKeys: String, CodingKey {
        case models, count
        case fetchedAt = "fetched_at"
    }
}

public struct UnfreezeResponse: Codable, Equatable, Sendable {
    public let ok: Bool?
    public let success: Bool?
    public let provider: String?
    public let frozenProviders: [FrozenProviderStatus]?

    enum CodingKeys: String, CodingKey {
        case ok, success, provider
        case frozenProviders = "frozen_providers"
    }
}

public struct AgentInfo: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let configPath: String?
    public let status: String?
    public let integrationMode: String?
    public let supportsProxy: Bool?
    public let activeMode: String?
    public let activeProvider: String?
    public let activeBaseURL: String?
    public let authConfigured: Bool?
    public let authMode: String?
    public let maskedAPIKey: String?
    public let activeModel: String?
    public let backupExists: Bool?
    public let cliInstalled: Bool?
    public let cliPath: String?
    public let runningSessions: Int?
    public let installCommand: String?
    public let installURL: String?

    enum CodingKeys: String, CodingKey {
        case id, name, status
        case configPath = "config_path"
        case integrationMode = "integration_mode"
        case supportsProxy = "supports_proxy"
        case activeMode = "active_mode"
        case activeProvider = "active_provider"
        case activeBaseURL = "active_base_url"
        case authConfigured = "auth_configured"
        case authMode = "auth_mode"
        case maskedAPIKey = "masked_api_key"
        case activeModel = "active_model"
        case backupExists = "backup_exists"
        case cliInstalled = "cli_installed"
        case cliPath = "cli_path"
        case runningSessions = "running_sessions"
        case installCommand = "install_command"
        case installURL = "install_url"
    }
}

public struct MCPToolDefinition: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
    public let name: String
    public let description: String?
}

public struct MCPAgentStatus: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let configPath: String?
    public let supported: Bool?
    public let configured: Bool?
    public let url: String?

    enum CodingKeys: String, CodingKey {
        case id, name, supported, configured, url
        case configPath = "config_path"
    }
}

public struct MCPAgentStatusResponse: Codable, Equatable, Sendable {
    public let endpoint: String?
    public let hasAPIKey: Bool?
    public let tools: [MCPToolDefinition]?
    public let agents: [MCPAgentStatus]?

    enum CodingKeys: String, CodingKey {
        case endpoint, tools, agents
        case hasAPIKey = "has_api_key"
    }
}

public struct MCPLibraryServer: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String?
    public let transport: String?
    public let command: String?
    public let args: [String]?
    public let url: String?
    public let env: [String: String]?
    public let headers: [String: String]?
    public let description: String?
    public let enabled: Bool?
    public let source: String?

    enum CodingKeys: String, CodingKey {
        case id, name, transport, command, args, url, env, headers, description, enabled, source
    }
}

public struct MCPLibraryView: Codable, Equatable, Sendable {
    public let servers: [MCPLibraryServer]?
    public let hubEndpoint: String?
    public let builtinEndpoint: String?

    enum CodingKeys: String, CodingKey {
        case servers
        case hubEndpoint = "hub_endpoint"
        case builtinEndpoint = "builtin_endpoint"
    }
}

public struct MCPTemplate: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String?
    public let description: String?
    public let transport: String?
    public let command: String?
    public let args: [String]?
    public let url: String?
    public let category: String?
}

public struct MCPTemplatesResponse: Codable, Equatable, Sendable {
    public let templates: [MCPTemplate]?
}

public struct MCPRegistryHit: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name ?? UUID().uuidString }
    public let name: String?
    public let description: String?
    public let version: String?
    public let url: String?
}

public struct SkillCellInfo: Codable, Equatable, Sendable {
    public let present: Bool?
    public let kind: String?
    public let target: String?
    public let broken: Bool?
    public let path: String?
}

public struct SkillInfo: Codable, Equatable, Sendable, Identifiable {
    public var id: String { name }
    public let name: String
    public let description: String?
    public let builtin: Bool?
    public let enabled: Bool?
    public let source: String?
    public let path: String?
    public let cells: [String: SkillCellInfo]?
}

public struct SkillsView: Codable, Equatable, Sendable {
    public let skills: [SkillInfo]?
    public let rootDir: String?

    enum CodingKeys: String, CodingKey {
        case skills
        case rootDir = "root_dir"
    }
}

public struct SkillSearchHit: Codable, Equatable, Sendable, Identifiable {
    public var id: String { repo ?? name ?? UUID().uuidString }
    public let name: String?
    public let description: String?
    public let repo: String?
    public let installs: Int?
}

public struct MediaTask: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let modality: String?
    public let provider: String?
    public let model: String?
    public let status: String?
    public let progress: Int?
    public let promptSummary: String?
    public let outputURL: String?
    public let error: String?
    public let createdAt: Int64?

    enum CodingKeys: String, CodingKey {
        case id, modality, provider, model, status, progress, error
        case promptSummary = "prompt_summary"
        case outputURL = "output_url"
        case createdAt = "created_at"
    }
}

public struct ImageGenItem: Codable, Equatable, Sendable {
    public let url: String?
    public let b64JSON: String?
    public let mimeType: String?
    public let revisedPrompt: String?

    enum CodingKeys: String, CodingKey {
        case url
        case b64JSON = "b64_json"
        case mimeType = "mime_type"
        case revisedPrompt = "revised_prompt"
    }
}

public struct ImageGenResult: Codable, Equatable, Sendable {
    public let created: Int64?
    public let data: [ImageGenItem]?
    public let model: String?
    public let providerUsed: String?

    enum CodingKeys: String, CodingKey {
        case created, data, model
        case providerUsed = "provider_used"
    }
}

/// Lightweight JSON wrapper for arbitrary fields like `custom_body`.
public struct AnyCodable: Codable, Equatable, Sendable {
    public let stringValue: String

    public init(_ stringValue: String) {
        self.stringValue = stringValue
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if let s = try? c.decode(String.self) { stringValue = s }
        else if let i = try? c.decode(Int.self) { stringValue = String(i) }
        else if let d = try? c.decode(Double.self) { stringValue = String(d) }
        else if let b = try? c.decode(Bool.self) { stringValue = String(b) }
        else if c.decodeNil() { stringValue = "null" }
        else { stringValue = "{}" }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        if let b = Bool(stringValue) { try c.encode(b) }
        else if let i = Int(stringValue) { try c.encode(i) }
        else if let d = Double(stringValue) { try c.encode(d) }
        else { try c.encode(stringValue) }
    }
}
