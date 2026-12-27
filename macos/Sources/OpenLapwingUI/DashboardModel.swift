import AppKit
import Foundation
import LapwingClient
import SwiftUI

enum DashboardTab: String, CaseIterable, Identifiable {
    case overview, providers, models, routes, agents, mcp, skills, logs, playground, settings

    var id: String { rawValue }

    var symbol: String {
        switch self {
        case .overview: return "square.grid.2x2"
        case .providers: return "square.stack.3d.up"
        case .models: return "shippingbox"
        case .routes: return "arrow.triangle.branch"
        case .agents: return "terminal"
        case .mcp: return "powerplug"
        case .skills: return "sparkles"
        case .logs: return "doc.text"
        case .playground: return "play.circle"
        case .settings: return "gearshape"
        }
    }

    var fallbackTitle: String {
        switch self {
        case .overview: return "Overview"
        case .providers: return "Providers"
        case .models: return "Models"
        case .routes: return "Routes"
        case .agents: return "Agents"
        case .mcp: return "MCP Server"
        case .skills: return "Skills"
        case .logs: return "Usage"
        case .playground: return "Playground"
        case .settings: return "Settings"
        }
    }

    var l10nKey: String { "nav.\(rawValue)" }
    var shortL10nKey: String { "nav.short_\(rawValue)" }
}

@MainActor
final class DashboardModel: ObservableObject {
    @Published var selectedTab: DashboardTab = .overview
    @Published var sidebarCollapsed = false
    @Published var localeCode: String = UserDefaults.standard.string(forKey: "LAPWING_LOCALE") ?? "en"
    @Published var l10n: L10n?

    @Published var health: HealthResponse?
    @Published var stats: StatsResponse?
    @Published var chart: ChartData?
    @Published var chartRange: String = "24h"
    @Published var config: ConfigResponse?
    @Published var routes: [RouteStatus] = []
    @Published var mediaPools: MediaPools?
    @Published var frozenProviders: [FrozenProviderStatus] = []

    @Published var models: [ModelEntry] = []
    @Published var modelsTotal = 0
    @Published var modelsOffset = 0
    @Published var modelsHasMore = false
    @Published var modelScores: [String: ModelScoreEntry] = [:]

    @Published var logs: [RequestMetric] = []
    @Published var recentLogs: [RequestMetric] = []
    @Published var logsTotal = 0
    @Published var logsPage = 1
    @Published var logsAnalytics: LogsAnalyticsResponse?

    @Published var agents: [AgentInfo] = []
    @Published var mcpAgentStatus: MCPAgentStatusResponse?
    @Published var mcpLibrary: MCPLibraryView?
    @Published var mcpTemplates: [MCPTemplate] = []
    @Published var skillsView: LapwingClient.SkillsView?
    @Published var mediaTasks: [MediaTask] = []

    @Published var errorMessage: String?
    @Published var statusMessage: String?
    @Published var isBusy = false
    @Published var endpointErrors: [String: String] = [:]

    // Cross-page navigation intents matching Go's App.tsx
    @Published var pendingAddProvider = false
    @Published var pendingProviderName: String? = nil
    @Published var pendingSettingsSection: String? = nil
    @Published var pendingPlaygroundModel: String? = nil
    @Published var pendingPlaygroundMode: String? = nil
    @Published var pendingLogsProvider: String? = nil

    let admin = AdminClient()
    let pageSize = 100

    init() {
        loadLocale(localeCode)
    }

    func loadLocale(_ code: String) {
        localeCode = code
        UserDefaults.standard.set(code, forKey: "LAPWING_LOCALE")
        if let loaded = L10n(locale: code, bundle: .main) {
            l10n = loaded
            return
        }
        // Fallback when running outside .app bundle during dev
        let resURL = URL(fileURLWithPath: CommandLine.arguments[0])
            .deletingLastPathComponent()
            .appendingPathComponent("../Resources/locales")
        if let loaded = L10n(locale: code, directory: resURL) {
            l10n = loaded
        } else {
            l10n = L10n(bundle: .main)
        }
    }

    func setAndPersistLocale(_ code: String) {
        loadLocale(code)
        Task { _ = try? await admin.saveUISettings(language: code) }
    }

    func t(_ key: String, fallback: String) -> String {
        l10n?.t(key, fallback: fallback) ?? fallback
    }

    func start() {
        Task { await reloadAll() }
    }

    /// Tracks which tab-specific data sets have been lazily loaded already.
    private var loadedDataTabs: Set<DashboardTab> = []

    /// Startup/refresh loads only the Overview essentials; secondary tabs
    /// fetch their own data lazily when first opened.
    func reloadAll() async {
        isBusy = true
        errorMessage = nil
        endpointErrors = [:]

        async let hTask: Void = fetchHealth()
        async let sTask: Void = fetchStats()
        async let cTask: Void = fetchChart(range: chartRange)
        async let cfgTask: Void = fetchConfig()
        async let rTask: Void = fetchRoutes()
        async let rlTask: Void = fetchRecentLogs()
        async let aTask: Void = fetchAgents(reportError: false)
        _ = await (hTask, sTask, cTask, cfgTask, rTask, rlTask, aTask)

        loadedDataTabs.insert(.overview)
        loadedDataTabs.insert(.providers)
        loadedDataTabs.insert(.routes)
        loadedDataTabs.insert(.agents)

        if let uiLang = try? await admin.uiSettings().language, !uiLang.isEmpty, uiLang != localeCode,
           UserDefaults.standard.string(forKey: "LAPWING_LOCALE") == nil {
            loadLocale(uiLang)
        }

        if let firstCritical = ["health", "stats", "config", "routes"]
            .compactMap({ endpointErrors[$0] })
            .first {
            errorMessage = firstCritical
        }
        isBusy = false
    }

    /// Lazily hydrate secondary tab data on first visit (never blocks tab switch).
    func ensureTabLoaded(_ tab: DashboardTab) async {
        guard !loadedDataTabs.contains(tab) else { return }
        loadedDataTabs.insert(tab)
        switch tab {
        case .models:
            async let mTask: Void = loadModels(offset: 0)
            async let scTask: Void = fetchModelScores()
            _ = await (mTask, scTask)
        case .logs:
            async let lTask: Void = loadLogs(page: 1)
            async let aTask: Void = fetchLogsAnalytics(range: "today")
            _ = await (lTask, aTask)
        case .mcp:
            await fetchMCP(reportError: false)
        case .skills:
            await fetchSkills(reportError: false)
        case .playground:
            async let scTask: Void = fetchModelScores()
            async let mtTask: Void = fetchMediaTasks(reportError: false)
            if models.isEmpty {
                async let mTask: Void = loadModels(offset: 0)
                _ = await (mTask, scTask, mtTask)
            } else {
                _ = await (scTask, mtTask)
            }
        default:
            break
        }
    }

    private func recordError(_ key: String, _ error: Error) {
        endpointErrors[key] = error.localizedDescription
    }

    func fetchHealth() async {
        do {
            health = try await admin.health()
            endpointErrors.removeValue(forKey: "health")
        } catch {
            recordError("health", error)
        }
    }

    func fetchStats() async {
        do {
            let s = try await admin.stats()
            stats = s
            frozenProviders = s.frozenProviders ?? []
            endpointErrors.removeValue(forKey: "stats")
        } catch {
            recordError("stats", error)
        }
    }

    func fetchChart(range: String) async {
        chartRange = range
        do {
            chart = try await admin.chart(range: range)
            endpointErrors.removeValue(forKey: "chart")
        } catch {
            recordError("chart", error)
        }
    }

    func fetchConfig() async {
        do {
            config = try await admin.config()
            endpointErrors.removeValue(forKey: "config")
        } catch {
            recordError("config", error)
        }
    }

    func fetchRoutes() async {
        do {
            let res = try await admin.routes()
            routes = res.routes
            mediaPools = res.mediaPools
            frozenProviders = res.frozenProviders ?? []
            endpointErrors.removeValue(forKey: "routes")
        } catch {
            recordError("routes", error)
        }
    }

    func fetchModelScores() async {
        do {
            let res = try await admin.modelScores()
            modelScores = res.scores
        } catch {
            // Optional decoration
        }
    }

    func loadModels(offset: Int, q: String? = nil, provider: String? = nil, free: Bool? = nil, all: Bool = true) async {
        do {
            let page = try await admin.models(offset: max(0, offset), limit: pageSize, q: q, provider: provider, free: free, all: all)
            models = page.data
            modelsTotal = page.total
            modelsOffset = page.offset
            modelsHasMore = page.hasMore
            endpointErrors.removeValue(forKey: "models")
        } catch {
            recordError("models", error)
        }
    }

    func fetchRecentLogs() async {
        do {
            let result = try await admin.logs(page: 1, pageSize: 10)
            recentLogs = result.items
        } catch {
            // Keep existing recent snapshot if transient failure occurs
        }
    }

    func loadLogs(
        page: Int,
        client: String? = nil,
        provider: String? = nil,
        model: String? = nil,
        status: String? = nil,
        range: String? = nil,
        keyword: String? = nil,
        statusCode: String? = nil,
        modality: String? = nil
    ) async {
        do {
            let result = try await admin.logs(
                page: max(1, page),
                pageSize: 50,
                client: client,
                provider: provider,
                model: model,
                status: status,
                statusCode: statusCode,
                modality: modality,
                range: range,
                keyword: keyword
            )
            logs = result.items
            logsTotal = result.total
            logsPage = result.page
            endpointErrors.removeValue(forKey: "logs")
        } catch {
            recordError("logs", error)
        }
    }

    func fetchLogsAnalytics(
        range: String,
        client: String? = nil,
        provider: String? = nil,
        model: String? = nil,
        status: String? = nil,
        statusCode: String? = nil,
        modality: String? = nil,
        keyword: String? = nil
    ) async {
        do {
            logsAnalytics = try await admin.logsAnalytics(
                range: range,
                client: client,
                provider: provider,
                model: model,
                status: status,
                statusCode: statusCode,
                modality: modality,
                keyword: keyword
            )
        } catch {
            // Keep UI responsive
        }
    }

    func fetchAgents(reportError: Bool = true) async {
        do {
            agents = try await admin.agents()
            endpointErrors.removeValue(forKey: "agents")
        } catch {
            if reportError { recordError("agents", error) }
        }
    }

    func fetchMCP(reportError: Bool = true) async {
        do {
            mcpAgentStatus = try await admin.mcpAgentStatus()
        } catch {
            if reportError { recordError("mcp", error) }
        }
        do {
            mcpLibrary = try await admin.mcpLibrary()
        } catch {
            if reportError { recordError("mcp_library", error) }
        }
        do {
            mcpTemplates = (try await admin.mcpTemplates()).templates ?? []
        } catch {
            // optional
        }
    }

    func fetchSkills(reportError: Bool = true) async {
        do {
            skillsView = try await admin.skills()
            endpointErrors.removeValue(forKey: "skills")
        } catch {
            if reportError { recordError("skills", error) }
        }
    }

    func fetchMediaTasks(reportError: Bool = true) async {
        do {
            mediaTasks = try await admin.mediaTasks()
        } catch {
            if reportError { recordError("media", error) }
        }
    }

    // MARK: - Actions

    func reloadGateway() async {
        do {
            let result = try await admin.reload()
            statusMessage = result.message ?? "Configuration reloaded"
            await reloadAll()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func togglePause() async {
        do {
            let result = try await admin.toggleGateway()
            statusMessage = result.paused == true ? "Gateway paused" : "Gateway resumed"
            await fetchHealth()
            await fetchStats()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func unfreeze(_ provider: String?) async {
        do {
            let res = try await admin.unfreezeProvider(provider)
            if let fp = res.frozenProviders { frozenProviders = fp }
            statusMessage = provider.map { "Unfroze \($0)" } ?? "Cleared frozen providers"
            await fetchStats()
            await fetchRoutes()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func saveDeviceConfig(_ updated: DeviceConfig) async -> Bool {
        do {
            let res = try await admin.saveConfig(updated)
            statusMessage = res.message ?? "Configuration saved"
            errorMessage = nil
            await reloadAll()
            return true
        } catch {
            errorMessage = error.localizedDescription
            return false
        }
    }

    func createRoute(_ route: RouteConfig) async -> String? {
        do {
            let res = try await admin.createRoute(route)
            statusMessage = res.message ?? "Route created"
            errorMessage = nil
            await fetchRoutes()
            await fetchConfig()
            await loadModels(offset: 0)
            await fetchHealth()
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func updateRoute(originalID: String, route: RouteConfig) async -> String? {
        do {
            let res = try await admin.updateRoute(originalID: originalID, route: route)
            statusMessage = res.message ?? "Route updated"
            errorMessage = nil
            await fetchRoutes()
            await fetchConfig()
            await loadModels(offset: 0)
            await fetchHealth()
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func deleteRoute(id: String) async -> String? {
        do {
            let res = try await admin.deleteRoute(id: id)
            statusMessage = res.message ?? "Route deleted"
            errorMessage = nil
            await fetchRoutes()
            await fetchConfig()
            await loadModels(offset: 0)
            await fetchHealth()
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func saveRoutes(_ updated: [RouteConfig]) async -> String? {
        do {
            let res = try await admin.saveRoutes(updated)
            statusMessage = res.message ?? "Routes saved"
            errorMessage = nil
            await fetchRoutes()
            await fetchConfig()
            await loadModels(offset: 0)
            await fetchHealth()
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func setDefaultModel(_ modelID: String) async {
        guard var dev = config?.config else { return }
        dev.defaultModel = modelID
        _ = await saveDeviceConfig(dev)
    }

    func clearLogs() async {
        do {
            _ = try await admin.clearLogs()
            statusMessage = "Logs cleared"
            await loadLogs(page: 1)
            await fetchRecentLogs()
            await fetchLogsAnalytics(range: "today")
            await fetchStats()
            await fetchChart(range: chartRange)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func copyToClipboard(_ text: String) {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        statusMessage = "Copied \(text)"
    }

    func exportBackup(passphrase: String, includeSecrets: Bool) async -> BackupExportResponse? {
        do {
            return try await admin.backupExport(passphrase: passphrase, includeSecrets: includeSecrets)
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }
    }

    func previewBackup(content: String, passphrase: String) async -> BackupPreview? {
        do {
            return try await admin.backupPreview(content: content, passphrase: passphrase)
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }
    }

    func importBackup(content: String, passphrase: String, applyDeviceSettings: Bool) async -> BackupImportResponse? {
        do {
            let result = try await admin.backupImport(
                content: content,
                passphrase: passphrase,
                mode: "merge",
                applyDeviceSettings: applyDeviceSettings
            )
            statusMessage = result.message ?? "Backup imported"
            await reloadAll()
            return result
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }
    }
}
