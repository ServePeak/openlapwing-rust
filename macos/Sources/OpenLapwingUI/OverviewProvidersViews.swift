import LapwingClient
import SwiftUI

struct OverviewView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Overview").font(.largeTitle.bold())
                if let health = model.health {
                    Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 8) {
                        GridRow { Text("Status"); Text(health.status).bold() }
                        GridRow { Text("Gateway URL"); Text("http://127.0.0.1:\(health.port)").textSelection(.enabled) }
                        GridRow { Text("Version"); Text(health.version ?? "—") }
                        GridRow { Text("Providers"); Text("\(health.providers ?? 0)") }
                        GridRow { Text("Models"); Text("\(health.models ?? 0)") }
                        GridRow { Text("Routes"); Text("\(health.routes ?? 0)") }
                        GridRow { Text("Paused"); Text((health.paused ?? false) ? "Yes" : "No") }
                    }
                    .padding()
                    .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
                }
                if let stats = model.stats {
                    Text("Usage").font(.title2.bold())
                    Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 8) {
                        GridRow { Text("Total requests"); Text("\(stats.totalRequests ?? 0)") }
                        GridRow { Text("Requests today"); Text("\(stats.requestsToday ?? 0)") }
                        GridRow { Text("Total tokens"); Text("\(stats.totalTokens ?? 0)") }
                        GridRow { Text("Cached tokens"); Text("\(stats.cachedTokens ?? 0)") }
                        GridRow { Text("Success rate"); Text(String(format: "%.1f%%", (stats.successRate ?? 0) * 100)) }
                        GridRow { Text("Average latency"); Text("\(stats.avgLatencyMS ?? 0) ms") }
                    }
                    .padding()
                    .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
                }
                if let message = model.statusMessage {
                    Text(message).foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(24)
        }
        .dashboardToolbar()
    }
}

struct ProvidersView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Providers").font(.largeTitle.bold()).padding(.horizontal)
            let providers = model.config?.config.providers ?? []
            if providers.isEmpty {
                Text("No providers configured.").foregroundStyle(.secondary).padding()
            } else {
                Table(providers, selection: .constant(Set<String>())) {
                    TableColumn("Name") { (p: ProviderRecord) in Text(p.name) }
                    TableColumn("Type") { (p: ProviderRecord) in Text(p.type ?? "—") }
                    TableColumn("Base URL") { (p: ProviderRecord) in Text(p.baseURL ?? "—") }
                    TableColumn("Models") { (p: ProviderRecord) in Text("\(p.models?.count ?? 0)") }
                }
            }
        }
        .dashboardToolbar()
    }
}

struct ModelsView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Models").font(.largeTitle.bold())
                Spacer()
                Text("\(model.modelsTotal) total")
                Button("Previous") { Task { await model.previousModelsPage() } }
                    .disabled(model.modelsOffset == 0)
                Button("Next") { Task { await model.nextModelsPage() } }
                    .disabled(!model.modelsHasMore)
            }
            .padding(.horizontal)
            Table(model.models) {
                TableColumn("Model") { (m: ModelEntry) in Text(m.id).textSelection(.enabled) }
                TableColumn("Providers") { (m: ModelEntry) in Text((m.providers ?? []).joined(separator: ", ")) }
                TableColumn("Context") { (m: ModelEntry) in Text(m.contextLength.map(String.init) ?? "—") }
                TableColumn("Available") { (m: ModelEntry) in Text((m.available ?? false) ? "Yes" : "No") }
            }
        }
        .dashboardToolbar()
    }
}

struct RoutesView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Routes").font(.largeTitle.bold()).padding(.horizontal)
            List(model.routes) { route in
                DisclosureGroup {
                    ForEach(Array((route.targets ?? []).enumerated()), id: \.offset) { _, target in
                        HStack {
                            Text(target.route ?? "\(target.provider ?? "")/\(target.model)")
                            Spacer()
                            if target.enabled == false { Text("disabled").foregroundStyle(.secondary) }
                            if target.available == false { Text("unavailable").foregroundStyle(.orange) }
                        }
                        .font(.callout)
                    }
                } label: {
                    HStack {
                        Text(route.id).bold()
                        Text(route.strategy ?? "").foregroundStyle(.secondary)
                        Spacer()
                        Text("\(route.availableTargets ?? 0)/\(route.totalTargets ?? 0) targets")
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .dashboardToolbar()
    }
}

struct LogsView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Logs").font(.largeTitle.bold())
                Spacer()
                Text("\(model.logsTotal) total")
                Button("Previous") { Task { await model.previousLogsPage() } }
                    .disabled(model.logsPage <= 1)
                Button("Next") { Task { await model.nextLogsPage() } }
                    .disabled(model.logsPage * 50 >= model.logsTotal)
            }
            .padding(.horizontal)
            Table(model.logs) {
                TableColumn("Time") { (r: RequestMetric) in Text(r.timestamp ?? "—") }
                TableColumn("Model") { (r: RequestMetric) in Text(r.model ?? r.requestedModel ?? "—") }
                TableColumn("Provider") { (r: RequestMetric) in Text(r.provider ?? "—") }
                TableColumn("Tokens") { (r: RequestMetric) in Text("\(r.totalTokens ?? 0)") }
                TableColumn("TTFT") { (r: RequestMetric) in Text(r.ttftMS.map { "\($0)ms" } ?? "—") }
                TableColumn("TPS") { (r: RequestMetric) in Text(r.outputTPS.map { String(format: "%.1f", $0) } ?? "—") }
                TableColumn("Attempts") { (r: RequestMetric) in Text("\(r.attempts?.count ?? 1)") }
                TableColumn("OK") { (r: RequestMetric) in Text((r.success ?? false) ? "Yes" : "No") }
            }
        }
        .dashboardToolbar()
    }
}
