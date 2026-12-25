import Foundation
import LapwingClient
import SwiftUI

enum DashboardTab: String, CaseIterable, Identifiable {
    case overview, providers, models, routes, logs, settings

    var id: String { rawValue }

    var title: String {
        switch self {
        case .overview: return "Overview"
        case .providers: return "Providers"
        case .models: return "Models"
        case .routes: return "Routes"
        case .logs: return "Logs"
        case .settings: return "Settings"
        }
    }

    var symbol: String {
        switch self {
        case .overview: return "gauge"
        case .providers: return "square.stack.3d.up"
        case .models: return "cpu"
        case .routes: return "arrow.triangle.branch"
        case .logs: return "list.bullet.rectangle"
        case .settings: return "gearshape"
        }
    }
}

@MainActor
final class DashboardModel: ObservableObject {
    @Published var selectedTab: DashboardTab = .overview
    @Published var health: HealthResponse?
    @Published var stats: StatsResponse?
    @Published var config: ConfigResponse?
    @Published var routes: [RouteStatus] = []
    @Published var models: [ModelEntry] = []
    @Published var modelsTotal = 0
    @Published var modelsOffset = 0
    @Published var modelsHasMore = false
    @Published var logs: [RequestMetric] = []
    @Published var logsTotal = 0
    @Published var logsPage = 1
    @Published var errorMessage: String?
    @Published var statusMessage: String?
    @Published var isBusy = false

    let admin = AdminClient()
    let pageSize = 100

    func start() {
        Task { await reloadAll() }
    }

    func reloadAll() async {
        isBusy = true
        errorMessage = nil
        do {
            health = try await admin.health()
            stats = try await admin.stats()
            config = try await admin.config()
            routes = try await admin.routes().routes
            await loadModels(offset: 0)
            await loadLogs(page: 1)
        } catch {
            errorMessage = error.localizedDescription
        }
        isBusy = false
    }

    func loadModels(offset: Int) async {
        do {
            let page = try await admin.models(offset: max(0, offset), limit: pageSize)
            models = page.data
            modelsTotal = page.total
            modelsOffset = page.offset
            modelsHasMore = page.hasMore
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func nextModelsPage() async {
        await loadModels(offset: modelsOffset + pageSize)
    }

    func previousModelsPage() async {
        await loadModels(offset: max(0, modelsOffset - pageSize))
    }

    func loadLogs(page: Int) async {
        do {
            let result = try await admin.logs(page: max(1, page), pageSize: 50)
            logs = result.items
            logsTotal = result.total
            logsPage = result.page
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func nextLogsPage() async {
        await loadLogs(page: logsPage + 1)
    }

    func previousLogsPage() async {
        await loadLogs(page: max(1, logsPage - 1))
    }

    func reloadGateway() async {
        do {
            let result = try await admin.reload()
            statusMessage = result.message ?? "Configuration reloaded"
            await reloadAll()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func exportBackup(passphrase: String, includeSecrets: Bool) async -> BackupExportResponse? {
        do {
            return try await admin.backupExport(
                passphrase: passphrase,
                includeSecrets: includeSecrets
            )
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }
    }

    func importBackup(
        content: String,
        passphrase: String,
        applyDeviceSettings: Bool
    ) async -> BackupImportResponse? {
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
