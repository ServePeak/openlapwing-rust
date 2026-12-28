import Charts
import LapwingClient
import SwiftUI

struct UsageLogsView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private enum UsageMetric: String, CaseIterable, Identifiable {
        case requests, tokens, cache, success
        var id: String { rawValue }
        var title: String {
            switch self {
            case .requests: return "Total Requests"
            case .tokens: return "Tokens Consumed"
            case .cache: return "Cache Hit Rate"
            case .success: return "Success Rate"
            }
        }
        var accent: Color {
            switch self {
            case .requests: return LapwingTheme.violet
            case .tokens: return LapwingTheme.indigo
            case .cache: return LapwingTheme.sky600
            case .success: return LapwingTheme.emerald
            }
        }
    }

    private enum ListTab: String, CaseIterable, Identifiable {
        case logs, clients, providers, models
        var id: String { rawValue }
    }

    private enum SortField: String {
        case name, requests, totalTokens, cacheHitRate, successRate, avgTPS, avgTTFT
    }

    // Filters
    @State private var range = "today"
    @State private var selectedClient = "all"
    @State private var selectedProvider = "all"
    @State private var selectedModel = "all"
    @State private var selectedStatus = "all"
    @State private var selectedModality = "all"
    @State private var searchText = ""
    @State private var debouncedSearch = ""
    @State private var debounceTask: Task<Void, Never>? = nil

    // Analytics & UI state
    @State private var activeMetric: UsageMetric = .tokens
    @State private var chartCollapsed = false
    @State private var hoveredLabel: String? = nil
    @State private var showTokensInfo = false
    @State private var showCacheInfo = false

    // Lower table state
    @State private var listTab: ListTab = .logs
    @State private var clientSortField: SortField = .requests
    @State private var clientSortDesc = true
    @State private var providerSortField: SortField = .requests
    @State private var providerSortDesc = true
    @State private var modelSortField: SortField = .requests
    @State private var modelSortDesc = true
    @StateObject private var logColumnStore = TableColumnStore(tableID: "usage_logs")
    @StateObject private var statsColumnStore = TableColumnStore(tableID: "usage_stats")
    @StateObject private var logRowStreamer = TableRowStreamer(viewportCap: 24, stepDelayMs: 12)
    @StateObject private var statsRowStreamer = TableRowStreamer(viewportCap: 24, stepDelayMs: 12)

    private var logColumns: [TableColumnSpec] {
        [
            TableColumnSpec(id: "time", title: model.t("logs.col_time", fallback: "Time"), defaultWidth: 68, minWidth: 52, maxWidth: 180),
            TableColumnSpec(id: "app", title: model.t("logs.col_app", fallback: "App"), defaultWidth: 128, minWidth: 72, maxWidth: 280),
            TableColumnSpec(id: "provider", title: model.t("logs.col_provider", fallback: "Provider"), defaultWidth: 158, minWidth: 80, maxWidth: 340),
            TableColumnSpec(id: "model", title: model.t("logs.col_model", fallback: "Model"), defaultWidth: 210, minWidth: 120, maxWidth: 600, hideable: false),
            TableColumnSpec(id: "input", title: model.t("logs.col_uncached_input", fallback: "New Input"), defaultWidth: 76, minWidth: 54, maxWidth: 160),
            TableColumnSpec(id: "output", title: model.t("logs.col_output", fallback: "Output"), defaultWidth: 66, minWidth: 50, maxWidth: 160),
            TableColumnSpec(id: "cache", title: model.t("logs.col_cached_hit", fallback: "Cache Hit"), defaultWidth: 74, minWidth: 54, maxWidth: 160),
            TableColumnSpec(id: "speed", title: model.t("logs.col_speed", fallback: "Speed"), defaultWidth: 90, minWidth: 60, maxWidth: 180),
            TableColumnSpec(id: "ttft", title: model.t("logs.col_ttft", fallback: "TTFT"), defaultWidth: 70, minWidth: 52, maxWidth: 160),
            TableColumnSpec(id: "status", title: model.t("logs.col_status", fallback: "Status"), defaultWidth: 66, minWidth: 52, maxWidth: 140),
        ]
    }

    private func statsColumns(nameTitle: String) -> [TableColumnSpec] {
        [
            TableColumnSpec(id: "name", title: nameTitle, defaultWidth: 260, minWidth: 120, maxWidth: 600, hideable: false),
            TableColumnSpec(id: "requests", title: model.t("overview.tab_requests", fallback: "Requests"), defaultWidth: 90, minWidth: 64, maxWidth: 200),
            TableColumnSpec(id: "tokens", title: model.t("overview.tab_tokens", fallback: "Total Tokens"), defaultWidth: 102, minWidth: 72, maxWidth: 220),
            TableColumnSpec(id: "cache", title: model.t("logs.col_cached_hit", fallback: "Cache Hit"), defaultWidth: 88, minWidth: 64, maxWidth: 180),
            TableColumnSpec(id: "success", title: model.t("logs.kpi_success_rate", fallback: "Success Rate"), defaultWidth: 100, minWidth: 72, maxWidth: 200),
            TableColumnSpec(id: "speed", title: model.t("logs.col_speed", fallback: "Avg Speed"), defaultWidth: 100, minWidth: 68, maxWidth: 200),
            TableColumnSpec(id: "ttft", title: model.t("logs.col_ttft", fallback: "Avg TTFT"), defaultWidth: 86, minWidth: 64, maxWidth: 180),
        ]
    }

    private func uCol(_ id: String, in cols: [TableColumnSpec]) -> TableColumnSpec {
        cols.first(where: { $0.id == id }) ?? cols[0]
    }

    // Drawer & confirm modal
    @State private var inspectedLog: RequestMetric? = nil
    @State private var clearConfirmOpen = false
    @State private var clearingLogs = false
    @State private var copiedJSON = false

    // MARK: - Helpers

    private var providerRecords: [ProviderRecord] {
        model.config?.config.providers ?? []
    }

    private func displayName(for id: String?) -> String {
        let trimmed = (id ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "-" }
        if let rec = providerRecords.first(where: { $0.name.lowercased() == trimmed.lowercased() }) {
            let lbl = (rec.label ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !lbl.isEmpty && !trimmed.lowercased().contains(lbl.lowercased()) {
                return "\(trimmed) · \(lbl)"
            }
        }
        return trimmed
    }

    private var filterClients: [String] {
        model.logsAnalytics?.filters?.clients ?? []
    }

    private var filterProviders: [String] {
        model.logsAnalytics?.filters?.providers ?? providerRecords.map(\.name)
    }

    private var filterModels: [String] {
        model.logsAnalytics?.filters?.models ?? []
    }

    private var dynamicStatusCodes: [Int] {
        (model.logsAnalytics?.filters?.statusCodes ?? [])
            .filter { $0 > 0 }
            .sorted()
    }

    private var resolvedStatusParams: (status: String?, statusCode: String?) {
        switch selectedStatus {
        case "all", "":
            return (nil, nil)
        case "success", "failed", "error":
            return (selectedStatus, nil)
        default:
            return (nil, selectedStatus)
        }
    }

    private var hasActiveFilters: Bool {
        selectedClient != "all" || selectedProvider != "all" || selectedModel != "all" || selectedStatus != "all" || selectedModality != "all" || !debouncedSearch.isEmpty || range != "today"
    }

    private var displayedLogs: [RequestMetric] {
        model.logs
    }

    private var sortedClients: [ClientUsageStat] {
        let list = model.logsAnalytics?.clients ?? []
        return list.sorted { a, b in
            let res: Bool
            switch clientSortField {
            case .name: res = a.client.localizedCaseInsensitiveCompare(b.client) == .orderedAscending
            case .requests: res = (a.requests ?? 0) < (b.requests ?? 0)
            case .totalTokens: res = (a.totalTokens ?? 0) < (b.totalTokens ?? 0)
            case .cacheHitRate: res = (a.cacheHitRate ?? 0) < (b.cacheHitRate ?? 0)
            case .successRate: res = (a.successRate ?? 0) < (b.successRate ?? 0)
            case .avgTPS: res = (a.avgTPS ?? 0) < (b.avgTPS ?? 0)
            case .avgTTFT: res = (a.avgTTFTMS ?? 0) < (b.avgTTFTMS ?? 0)
            }
            return clientSortDesc ? !res : res
        }
    }

    private var sortedProviders: [ProviderUsageStat] {
        let list = model.logsAnalytics?.providers ?? []
        return list.sorted { a, b in
            let res: Bool
            switch providerSortField {
            case .name: res = a.provider.localizedCaseInsensitiveCompare(b.provider) == .orderedAscending
            case .requests: res = (a.requests ?? 0) < (b.requests ?? 0)
            case .totalTokens: res = (a.totalTokens ?? 0) < (b.totalTokens ?? 0)
            case .cacheHitRate: res = (a.cacheHitRate ?? 0) < (b.cacheHitRate ?? 0)
            case .successRate: res = (a.successRate ?? 0) < (b.successRate ?? 0)
            case .avgTPS: res = (a.avgTPS ?? 0) < (b.avgTPS ?? 0)
            case .avgTTFT: res = (a.avgTTFTMS ?? 0) < (b.avgTTFTMS ?? 0)
            }
            return providerSortDesc ? !res : res
        }
    }

    private var sortedModels: [ModelUsageStat] {
        let list = model.logsAnalytics?.models ?? []
        return list.sorted { a, b in
            let res: Bool
            switch modelSortField {
            case .name: res = a.model.localizedCaseInsensitiveCompare(b.model) == .orderedAscending
            case .requests: res = (a.requests ?? 0) < (b.requests ?? 0)
            case .totalTokens: res = (a.totalTokens ?? 0) < (b.totalTokens ?? 0)
            case .cacheHitRate: res = (a.cacheHitRate ?? 0) < (b.cacheHitRate ?? 0)
            case .successRate: res = (a.successRate ?? 0) < (b.successRate ?? 0)
            case .avgTPS: res = (a.avgTPS ?? 0) < (b.avgTPS ?? 0)
            case .avgTTFT: res = (a.avgTTFTMS ?? 0) < (b.avgTTFTMS ?? 0)
            }
            return modelSortDesc ? !res : res
        }
    }

    private var isHourlySeries: Bool {
        range == "today" || range == "24h"
    }

    private func seriesValue(_ pt: UsageSeriesPoint, metric: UsageMetric) -> Double {
        switch metric {
        case .requests: return Double(pt.requests ?? 0)
        case .tokens: return Double(pt.tokens ?? 0)
        case .cache: return pt.cacheHitRate ?? 0
        case .success: return pt.successRate ?? 0
        }
    }

    // MARK: - Body

    var body: some View {
        ZStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    headerBar
                    filterCard
                    analyticsCard
                    lowerTableCard
                }
                .padding(24)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            if let detail = inspectedLog {
                requestDetailDrawer(detail)
                    .zIndex(20)
            }

            if clearConfirmOpen {
                CenteredModal(width: 440, onClose: { if !clearingLogs { clearConfirmOpen = false } }) {
                    ConfirmDialogView(
                        title: model.t("logs.btn_clear_logs", fallback: "Clear Usage Logs"),
                        description: model.t("settings.confirm_clear_logs", fallback: "Permanently delete all recorded request logs and usage analytics history? This action cannot be undone."),
                        icon: "trash.fill",
                        confirmLabel: model.t("logs.btn_clear_confirm", fallback: "Clear Logs"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .danger,
                        loading: clearingLogs,
                        onConfirm: { Task { await confirmClearLogs() } },
                        onCancel: { if !clearingLogs { clearConfirmOpen = false } }
                    )
                }
                .zIndex(30)
            }
        }
        .animation(.easeOut(duration: 0.2), value: inspectedLog?.id)
        .onAppear {
            if let pending = model.pendingLogsProvider, !pending.isEmpty {
                selectedProvider = pending
                model.pendingLogsProvider = nil
            }
            Task { await refreshData(page: 1) }
        }
        .task {
            // Keep Usage Analytics & Logs fresh every 60s only while the tab is active.
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 60_000_000_000)
                if Task.isCancelled { break }
                if model.selectedTab == .logs {
                    await refreshData(page: max(1, model.logsPage))
                }
            }
        }
        .onChange(of: model.pendingLogsProvider) { _, newVal in
            if let pending = newVal, !pending.isEmpty {
                selectedProvider = pending
                model.pendingLogsProvider = nil
                Task { await refreshData(page: 1) }
            }
        }
        .onChange(of: searchText) { _, newVal in
            debounceTask?.cancel()
            debounceTask = Task {
                try? await Task.sleep(nanoseconds: 300_000_000)
                if !Task.isCancelled {
                    debouncedSearch = newVal
                    await refreshData(page: 1)
                }
            }
        }
    }

    // MARK: - Header

    private var headerBar: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(model.t("logs.analytics_title", fallback: "Usage Analytics"))
                .font(.system(size: 24, weight: .bold))
                .foregroundStyle(LapwingTheme.text900(scheme))
            Text(model.t("logs.analytics_subtitle", fallback: "Usage metrics from requests served by this gateway (no pricing / no external fetches)"))
                .font(.system(size: 12.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    // MARK: - Filter Bar

    private var filterCard: some View {
        LapwingCard(padding: 13, cornerRadius: 14) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 10) {
                    Picker("", selection: $range) {
                        Text(model.t("logs.range_today", fallback: "Today")).tag("today")
                        Text(model.t("logs.range_24h", fallback: "Last 24h")).tag("24h")
                        Text(model.t("logs.range_7d", fallback: "Last 7d")).tag("7d")
                        Text(model.t("logs.range_30d", fallback: "Last 30d")).tag("30d")
                        Text(model.t("logs.range_all", fallback: "All Time")).tag("all")
                    }
                    .labelsHidden()
                    .frame(width: 130)
                    .onChange(of: range) { _, _ in
                        Task { await refreshData(page: 1) }
                    }
                    Spacer()
                    if hasActiveFilters {
                        Button {
                            range = "today"
                            selectedClient = "all"
                            selectedProvider = "all"
                            selectedModel = "all"
                            selectedStatus = "all"
                            selectedModality = "all"
                            searchText = ""
                            debouncedSearch = ""
                            Task { await refreshData(page: 1) }
                        } label: {
                            Label(model.t("logs.btn_reset_filters", fallback: "Reset"), systemImage: "line.3.horizontal.decrease.circle")
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    }
                }

                // Provider quick chips strip
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 7) {
                        providerQuickChip("all", label: model.t("logs.filter_all_short", fallback: "All"), isAll: true)
                        ForEach(filterProviders, id: \.self) { pid in
                            providerQuickChip(pid, label: displayName(for: pid), isAll: false)
                        }
                    }
                }

                // Client (Agent/harness), Provider & Model dropdowns
                HStack(spacing: 10) {
                    Picker("", selection: $selectedClient) {
                        Text(model.t("logs.filter_all_clients", fallback: "All Clients")).tag("all")
                        ForEach(filterClients, id: \.self) { cid in
                            Text(cid).tag(cid)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 180)
                    .onChange(of: selectedClient) { _, _ in
                        Task { await refreshData(page: 1) }
                    }

                    Picker("", selection: $selectedProvider) {
                        Text(model.t("logs.all_providers", fallback: "All Providers")).tag("all")
                        ForEach(filterProviders, id: \.self) { pid in
                            Text(displayName(for: pid)).tag(pid)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 210)
                    .onChange(of: selectedProvider) { _, _ in
                        Task { await refreshData(page: 1) }
                    }

                    Picker("", selection: $selectedModel) {
                        Text(model.t("logs.all_models", fallback: "All Models")).tag("all")
                        ForEach(filterModels, id: \.self) { m in
                            Text(m).tag(m)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 210)
                    .onChange(of: selectedModel) { _, _ in
                        Task { await refreshData(page: 1) }
                    }

                    Spacer()
                }
            }
        }
    }

    private func providerQuickChip(_ id: String, label: String, isAll: Bool) -> some View {
        let active = selectedProvider == id
        return Button {
            selectedProvider = id
            Task { await refreshData(page: 1) }
        } label: {
            HStack(spacing: 5) {
                if !isAll {
                    ProviderGlyph(name: label, type: id, size: 15)
                }
                Text(label)
                    .font(.system(size: 11.5, weight: active ? .semibold : .medium))
                    .lineLimit(1)
                    .frame(maxWidth: isAll ? nil : 165, alignment: .leading)
            }
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .padding(.horizontal, isAll ? 12 : 9)
            .padding(.vertical, 5)
            .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
            .overlay(Capsule().strokeBorder(active ? Color.clear : LapwingTheme.border(scheme), lineWidth: 0.85))
        }
        .buttonStyle(.plain)
        .fixedSize(horizontal: true, vertical: false)
    }

    // MARK: - Analytics KPI Tabs & Chart

    private var analyticsCard: some View {
        let s = model.logsAnalytics?.summary
        let totalReq = s?.totalRequests ?? model.stats?.requestsToday ?? 0
        let okReq = s?.successRequests ?? 0
        let totalTok = s?.totalTokens ?? model.stats?.tokensToday ?? 0
        let uncachedIn = s?.uncachedInputTokens ?? max(0, (s?.promptTokens ?? 0) - (s?.cachedTokens ?? 0))
        let outTok = s?.completionTokens ?? 0
        let cachedTok = s?.cachedTokens ?? 0
        let reasoningTok = s?.reasoningTokens ?? 0
        let cacheRate = s?.cacheHitRate ?? 0
        let succRate = s?.successRate ?? model.stats?.successRate ?? 0
        let avgTTFT = s?.avgTTFTMS ?? 0
        let avgTPS = s?.avgTPS ?? 0
        let series = model.logsAnalytics?.series ?? []

        return LapwingCard(padding: 0, cornerRadius: 16) {
            VStack(spacing: 0) {
                HStack(spacing: 0) {
                    kpiTab(
                        .requests,
                        title: model.t("logs.kpi_requests", fallback: "Total Requests"),
                        value: "\(totalReq)",
                        sub: model.t("logs.kpi_requests_sub", fallback: "\(okReq) succeeded").replacingOccurrences(of: "{{count}}", with: "\(okReq)"),
                        info: nil
                    )
                    kpiTab(
                        .tokens,
                        title: model.t("logs.kpi_tokens", fallback: "Tokens Consumed"),
                        value: LapwingTheme.formatCompact(totalTok),
                        sub: model.t("logs.kpi_tokens_sub", fallback: "New Input \(LapwingTheme.formatCompact(uncachedIn)) · Output \(LapwingTheme.formatCompact(outTok))")
                            .replacingOccurrences(of: "{{input}}", with: LapwingTheme.formatCompact(uncachedIn))
                            .replacingOccurrences(of: "{{output}}", with: LapwingTheme.formatCompact(outTok)),
                        info: .tokens(uncachedIn: uncachedIn, output: outTok, cached: cachedTok, reasoning: reasoningTok)
                    )
                    kpiTab(
                        .cache,
                        title: model.t("logs.kpi_cache_hit_rate", fallback: "Cache Hit Rate"),
                        value: String(format: "%.1f%%", cacheRate),
                        sub: model.t("logs.kpi_cache_sub", fallback: "\(LapwingTheme.formatCompact(cachedTok)) cached").replacingOccurrences(of: "{{cached}}", with: LapwingTheme.formatCompact(cachedTok)),
                        info: .cache(cached: cachedTok, prompt: s?.promptTokens ?? 0)
                    )
                    kpiTab(
                        .success,
                        title: model.t("logs.kpi_success_rate", fallback: "Success Rate"),
                        value: String(format: "%.1f%%", succRate),
                        sub: (avgTTFT > 0 || avgTPS > 0)
                            ? "TTFT ≈\(formatCompactMS(Int(avgTTFT.rounded()))) · ≈\(Int(avgTPS.rounded())) tok/s"
                            : model.t("logs.kpi_success_sub", fallback: "\(okReq) / \(totalReq) succeeded").replacingOccurrences(of: "{{ok}}", with: "\(okReq)").replacingOccurrences(of: "{{total}}", with: "\(totalReq)"),
                        info: nil
                    )
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Centered collapse chevron pill
                ZStack {
                    Color.clear.frame(height: 1)
                    Button {
                        withAnimation(.easeInOut(duration: 0.18)) { chartCollapsed.toggle() }
                    } label: {
                        Image(systemName: chartCollapsed ? "chevron.down" : "chevron.up")
                            .font(.system(size: 10, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .frame(width: 24, height: 24)
                            .background(Circle().fill(LapwingTheme.panel(scheme)))
                            .overlay(Circle().strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .zIndex(5)
                }
                .frame(height: 0)

                if !chartCollapsed {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Text("\(localizedMetricTitle(activeMetric)) · \(isHourlySeries ? model.t("logs.chart_by_hour", fallback: "Hourly") : model.t("logs.chart_by_day", fallback: "Daily"))")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                            Spacer()
                            if let hovered = hoveredPoint(in: series) {
                                tooltipChip(hovered)
                            } else if let peak = peakPoint(in: series) {
                                tooltipChip(peak, isPeak: true)
                            } else {
                                Text("\(series.count) \(isHourlySeries ? model.t("logs.chart_unit_hours", fallback: "hours") : model.t("logs.chart_unit_days", fallback: "days"))")
                                    .font(.system(size: 11))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                        }

                        if series.isEmpty {
                            Text(model.t("logs.chart_empty", fallback: "No time-series data for this range."))
                                .font(.system(size: 12))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .frame(maxWidth: .infinity, minHeight: 170)
                                .background(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4, 4])))
                        } else {
                            usageChart(series: series)
                        }
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 16)
                    .padding(.bottom, 14)
                } else {
                    Spacer().frame(height: 14)
                }
            }
        }
    }

    private enum InfoKind {
        case tokens(uncachedIn: Int, output: Int, cached: Int, reasoning: Int)
        case cache(cached: Int, prompt: Int)
    }

    private func kpiTab(_ kind: UsageMetric, title: String, value: String, sub: String, info: InfoKind?) -> some View {
        let active = activeMetric == kind
        return Button {
            activeMetric = kind
        } label: {
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 5) {
                    Text(title)
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    if let info {
                        infoButton(info)
                    }
                }
                Text(value)
                    .font(.system(size: 24, weight: .bold))
                    .monospacedDigit()
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(sub)
                    .font(.system(size: 11))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 18)
            .padding(.vertical, 15)
            .background(active ? LapwingTheme.tint50(LapwingTheme.violet500, scheme) : Color.clear)
            .overlay(alignment: .bottom) {
                if active {
                    Rectangle().fill(LapwingTheme.violet500).frame(height: 2)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func infoButton(_ kind: InfoKind) -> some View {
        let binding: Binding<Bool> = {
            switch kind {
            case .tokens: return $showTokensInfo
            case .cache: return $showCacheInfo
            }
        }()
        return Button {
            binding.wrappedValue.toggle()
        } label: {
            Image(systemName: "questionmark.circle")
                .font(.system(size: 12))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
        .buttonStyle(.plain)
        .popover(isPresented: binding, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 6) {
                switch kind {
                case .tokens(let uncachedIn, let output, let cached, let reasoning):
                    Text(model.t("logs.kpi_tokens_breakdown", fallback: "Token Breakdown")).font(.system(size: 11.5, weight: .bold))
                    breakdownRow(model.t("logs.col_uncached_input", fallback: "New Input"), uncachedIn)
                    breakdownRow(model.t("logs.col_output", fallback: "Output"), output)
                    breakdownRow(model.t("logs.col_cached_hit", fallback: "Cache Hit"), cached)
                    breakdownRow(model.t("logs.reasoning_tokens", fallback: "Reasoning"), reasoning)
                case .cache(let cached, let prompt):
                    Text(model.t("logs.kpi_cache_hit_rate", fallback: "Cache Hit Formula")).font(.system(size: 11.5, weight: .bold))
                    Text(model.t("logs.kpi_cache_tooltip", fallback: "Cached tokens divided by total prompt tokens (\(LapwingTheme.formatCompact(cached)) / \(LapwingTheme.formatCompact(prompt))).")
                        .replacingOccurrences(of: "{{cached}}", with: LapwingTheme.formatCompact(cached))
                        .replacingOccurrences(of: "{{prompt}}", with: LapwingTheme.formatCompact(prompt)))
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(12)
            .frame(width: 230)
            .background(LapwingTheme.panel(scheme))
        }
    }

    private func breakdownRow(_ label: String, _ value: Int, compact: Bool = false) -> some View {
        HStack {
            Text(label).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
            Spacer()
            Text(compact ? LapwingTheme.formatCompact(value) : "\(value.formatted())")
                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                .help("\(value.formatted())")
        }
    }

    private func usageChart(series: [UsageSeriesPoint]) -> some View {
        let accent = activeMetric.accent
        let step = max(1, Int(ceil(Double(series.count) / 6.0)))
        let tickLabels: [String] = series.enumerated().compactMap { idx, pt in
            (idx == 0 || idx == series.count - 1 || idx % step == 0) ? pt.label : nil
        }

        return Chart {
            ForEach(series) { pt in
                let val = seriesValue(pt, metric: activeMetric)
                AreaMark(
                    x: .value("Time", pt.label),
                    y: .value(activeMetric.title, val)
                )
                .interpolationMethod(.catmullRom)
                .foregroundStyle(
                    LinearGradient(
                        colors: [accent.opacity(0.32), accent.opacity(0.02)],
                        startPoint: .top,
                        endPoint: .bottom
                    )
                )
                LineMark(
                    x: .value("Time", pt.label),
                    y: .value(activeMetric.title, val)
                )
                .interpolationMethod(.catmullRom)
                .foregroundStyle(accent)
                .lineStyle(StrokeStyle(lineWidth: 2.2, lineCap: .round))
            }

            if let hov = hoveredLabel, let pt = series.first(where: { $0.label == hov }) {
                RuleMark(x: .value("Hover", hov))
                    .foregroundStyle(accent.opacity(0.55))
                    .lineStyle(StrokeStyle(lineWidth: 1.2, dash: [3, 3]))
                PointMark(
                    x: .value("Time", pt.label),
                    y: .value(activeMetric.title, seriesValue(pt, metric: activeMetric))
                )
                .symbolSize(52)
                .foregroundStyle(accent)
            }
        }
        .chartXAxis {
            AxisMarks(values: tickLabels) { val in
                AxisValueLabel {
                    if let s = val.as(String.self) {
                        Text(s.count > 10 ? String(s.suffix(5)) : s)
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
            }
        }
        .chartYAxis {
            AxisMarks(position: .leading, values: .automatic(desiredCount: 4)) { val in
                AxisGridLine(stroke: StrokeStyle(lineWidth: 0.6, dash: [4, 4]))
                    .foregroundStyle(LapwingTheme.borderSubtle(scheme))
                AxisValueLabel {
                    if let d = val.as(Double.self) {
                        Text(activeMetric == .cache || activeMetric == .success ? String(format: "%.0f%%", d) : LapwingTheme.formatCompact(Int(d.rounded())))
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
            }
        }
        .chartOverlay { proxy in
            GeometryReader { geo in
                Rectangle()
                    .fill(Color.clear)
                    .contentShape(Rectangle())
                    .onContinuousHover { phase in
                        switch phase {
                        case .active(let loc):
                            guard let plotFrame = proxy.plotFrame else { return }
                            let x = loc.x - geo[plotFrame].origin.x
                            if let lbl: String = proxy.value(atX: x) {
                                hoveredLabel = lbl
                            }
                        case .ended:
                            hoveredLabel = nil
                        }
                    }
            }
        }
        .frame(height: 176)
    }

    private func hoveredPoint(in series: [UsageSeriesPoint]) -> UsageSeriesPoint? {
        guard let hoveredLabel else { return nil }
        return series.first(where: { $0.label == hoveredLabel })
    }

    private func peakPoint(in series: [UsageSeriesPoint]) -> UsageSeriesPoint? {
        guard let maxPt = series.max(by: { seriesValue($0, metric: activeMetric) < seriesValue($1, metric: activeMetric) }),
              seriesValue(maxPt, metric: activeMetric) > 0 else { return nil }
        return maxPt
    }

    private func tooltipChip(_ pt: UsageSeriesPoint, isPeak: Bool = false) -> some View {
        HStack(spacing: 8) {
            Text(isPeak ? "Peak \(pt.label)" : pt.label)
                .font(.system(size: 10.5, weight: .bold, design: .monospaced))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
            Text("\(pt.requests ?? 0) req")
                .font(.system(size: 10.5, design: .monospaced))
            Text("\(LapwingTheme.formatCompact(pt.tokens ?? 0)) tok")
                .font(.system(size: 10.5, design: .monospaced))
            Text(String(format: "%.1f%% cache", pt.cacheHitRate ?? 0))
                .font(.system(size: 10.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.sky, scheme))
            Text(String(format: "%.1f%% ok", pt.successRate ?? 0))
                .font(.system(size: 10.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
        }
        .padding(.horizontal, 9)
        .padding(.vertical, 3.5)
        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
    }

    // MARK: - Lower Card (Tabs + Tables + Pagination)

    private var lowerTableCard: some View {
        LapwingCard(padding: 0, cornerRadius: 16) {
            VStack(spacing: 0) {
                // Toolbar (scrolls horizontally on narrow windows while keeping Trash pinned right)
                HStack(spacing: 8) {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            HStack(spacing: 2) {
                                subTab(.logs, model.t("logs.tab_requests", fallback: "Request Logs"), model.logsTotal)
                                subTab(.clients, model.t("logs.tab_clients", fallback: "Agent"), model.logsAnalytics?.clients?.count ?? 0)
                                subTab(.providers, model.t("logs.tab_providers", fallback: "Providers"), model.logsAnalytics?.providers?.count ?? 0)
                                subTab(.models, model.t("logs.tab_models", fallback: "Models"), model.logsAnalytics?.models?.count ?? 0)
                            }
                            .padding(3)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))

                            if listTab == .logs {
                                HStack(spacing: 6) {
                                    Image(systemName: "magnifyingglass")
                                        .font(.system(size: 11.5))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    TextField(model.t("logs.search_id_placeholder", fallback: "Search ID, model, error, or app"), text: $searchText)
                                        .textFieldStyle(.plain)
                                        .font(.system(size: 11.5))
                                    if !searchText.isEmpty {
                                        Button {
                                            searchText = ""
                                            debouncedSearch = ""
                                            Task { await refreshData(page: 1) }
                                        } label: {
                                            Image(systemName: "xmark.circle.fill")
                                                .font(.system(size: 11.5))
                                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        }
                                        .buttonStyle(.plain)
                                    }
                                }
                                .padding(.horizontal, 9)
                                .padding(.vertical, 6)
                                .frame(width: 190)
                                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                                Picker("", selection: $selectedStatus) {
                                    Text(model.t("logs.status_filter_all", fallback: "All Status Codes")).tag("all")
                                    Text(model.t("logs.status_filter_2xx", fallback: "2xx Success")).tag("2xx")
                                    Text(model.t("logs.status_filter_error", fallback: "Errors")).tag("error")
                                    if dynamicStatusCodes.isEmpty {
                                        Text("429 Rate Limit").tag("429")
                                        Text("500 Server Error").tag("500")
                                    } else {
                                        ForEach(dynamicStatusCodes, id: \.self) { code in
                                            Text("HTTP \(code)").tag("\(code)")
                                        }
                                        if !["all", "2xx", "error", "success", "failed"].contains(selectedStatus),
                                           !dynamicStatusCodes.map(String.init).contains(selectedStatus) {
                                            Text("HTTP \(selectedStatus)").tag(selectedStatus)
                                        }
                                    }
                                }
                                .labelsHidden()
                                .frame(width: 138)
                                .onChange(of: selectedStatus) { _, _ in
                                    Task { await refreshData(page: 1) }
                                }

                                Picker("", selection: $selectedModality) {
                                    Text(model.t("multimodal.mod_all", fallback: "All")).tag("all")
                                    Text(model.t("multimodal.mod_chat", fallback: "Chat")).tag("chat")
                                    Text(model.t("multimodal.tab_image", fallback: "Image")).tag("image")
                                    Text(model.t("multimodal.sub_tts", fallback: "TTS")).tag("audio_tts")
                                    Text(model.t("multimodal.sub_stt", fallback: "STT")).tag("audio_stt")
                                    Text(model.t("multimodal.sub_music", fallback: "Music")).tag("music")
                                    Text(model.t("multimodal.tab_video", fallback: "Video")).tag("video")
                                }
                                .labelsHidden()
                                .frame(width: 98)
                                .onChange(of: selectedModality) { _, _ in
                                    Task { await refreshData(page: 1) }
                                }
                            }
                        }
                    }

                    Spacer(minLength: 0)

                    Button {
                        clearConfirmOpen = true
                    } label: {
                        Image(systemName: "trash")
                            .font(.system(size: 12))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .frame(width: 28, height: 28)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .help(model.t("logs.btn_clear_logs", fallback: "Clear logs"))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 11)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                switch listTab {
                case .logs:
                    logsTable
                    logsPaginationFooter
                case .clients:
                    clientsTable
                case .providers:
                    providersTable
                case .models:
                    modelsTable
                }
            }
        }
    }

    private func subTab(_ tab: ListTab, _ title: String, _ count: Int) -> some View {
        let active = listTab == tab
        return Button { listTab = tab } label: {
            HStack(spacing: 5) {
                Text(title).font(.system(size: 11.5, weight: active ? .semibold : .medium))
                Text("\(count)")
                    .font(.system(size: 10, weight: .bold, design: .monospaced))
                    .foregroundStyle(active ? LapwingTheme.text700(scheme) : LapwingTheme.mutedText(scheme))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(Capsule().fill(LapwingTheme.slate100(scheme)))
            }
            .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(RoundedRectangle(cornerRadius: 7).fill(active ? LapwingTheme.panel(scheme) : Color.clear))
            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(active ? LapwingTheme.border(scheme) : Color.clear, lineWidth: 0.75))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Request Logs 10-Column Table

    private var logsTable: some View {
        let cols = logColumns
        let spacing: CGFloat = 8
        let hPad: CGFloat = 14
        let contentWidth = logColumnStore.totalWidth(for: cols, spacing: spacing, horizontalPadding: hPad)
        let timeSpec = uCol("time", in: cols)
        let appSpec = uCol("app", in: cols)
        let provSpec = uCol("provider", in: cols)
        let modelSpec = uCol("model", in: cols)
        let inputSpec = uCol("input", in: cols)
        let outputSpec = uCol("output", in: cols)
        let cacheSpec = uCol("cache", in: cols)
        let speedSpec = uCol("speed", in: cols)
        let ttftSpec = uCol("ttft", in: cols)
        let statusSpec = uCol("status", in: cols)

        return GeometryReader { geo in
            let w = max(geo.size.width, contentWidth)
            let extra = max(0, w - contentWidth)
            ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                VStack(spacing: 0) {
                    HStack(spacing: spacing) {
                        if logColumnStore.isVisible(timeSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: timeSpec, alignment: .leading) {
                                Text(timeSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        if logColumnStore.isVisible(appSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: appSpec, alignment: .leading) {
                                Text(appSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        if logColumnStore.isVisible(provSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: provSpec, alignment: .leading) {
                                Text(provSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        ResizableColumnHeaderCell(store: logColumnStore, spec: modelSpec, alignment: .leading, extraWidth: extra) {
                            Text(modelSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                        }
                        if logColumnStore.isVisible(inputSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: inputSpec, alignment: .trailing) {
                                Text(inputSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        if logColumnStore.isVisible(outputSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: outputSpec, alignment: .trailing) {
                                Text(outputSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        if logColumnStore.isVisible(cacheSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: cacheSpec, alignment: .trailing) {
                                Text(cacheSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        if logColumnStore.isVisible(speedSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: speedSpec, alignment: .trailing) {
                                Text(speedSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        if logColumnStore.isVisible(ttftSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: ttftSpec, alignment: .trailing) {
                                Text(ttftSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        if logColumnStore.isVisible(statusSpec) {
                            ResizableColumnHeaderCell(store: logColumnStore, spec: statusSpec, alignment: .trailing) {
                                Text(statusSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .padding(.horizontal, hPad)
                    .padding(.vertical, 9)
                    .background(LapwingTheme.surface(scheme).opacity(0.65))
                    .columnVisibilityMenu(store: logColumnStore, columns: cols)

                    Divider().background(LapwingTheme.borderSubtle(scheme))

                    if displayedLogs.isEmpty {
                        Text(model.t("logs.no_logs", fallback: "No request logs match these filters."))
                            .font(.system(size: 12.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .frame(maxWidth: .infinity, minHeight: 170)
                    } else {
                        ScrollView(.vertical) {
                            LazyVStack(spacing: 0) {
                                ForEach(logRowStreamer.slice(displayedLogs)) { r in
                                    let uncached = r.uncachedInputTokens ?? max(0, (r.promptTokens ?? 0) - (r.cachedTokens ?? 0))
                                    let ok = r.success != false
                                    Button {
                                        inspectedLog = r
                                        copiedJSON = false
                                    } label: {
                                        HStack(spacing: spacing) {
                                            if logColumnStore.isVisible(timeSpec) {
                                                Text(LapwingTheme.shortTime(r.timestamp))
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: timeSpec), alignment: .leading)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(appSpec) {
                                                HStack(spacing: 5) {
                                                    ProviderGlyph(name: r.client ?? "gateway", type: r.client, size: 16)
                                                    Text(r.client ?? "gateway")
                                                        .font(.system(size: 11.5, weight: .medium))
                                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                                        .lineLimit(1)
                                                }
                                                .frame(width: logColumnStore.width(for: appSpec), alignment: .leading)
                                                .clipped()
                                            }

                                            if logColumnStore.isVisible(provSpec) {
                                                HStack(spacing: 5) {
                                                    ProviderGlyph(name: displayName(for: r.provider), type: r.provider, size: 16)
                                                    Text(displayName(for: r.provider))
                                                        .font(.system(size: 11.5))
                                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                                        .lineLimit(1)
                                                }
                                                .frame(width: logColumnStore.width(for: provSpec), alignment: .leading)
                                                .clipped()
                                            }

                                            Text(r.model ?? r.requestedModel ?? "-")
                                                .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                                                .foregroundStyle(LapwingTheme.text900(scheme))
                                                .lineLimit(1)
                                                .frame(width: logColumnStore.width(for: modelSpec) + extra, alignment: .leading)
                                                .clipped()

                                            if logColumnStore.isVisible(inputSpec) {
                                                Text(LapwingTheme.formatCompact(uncached))
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: inputSpec), alignment: .trailing)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(outputSpec) {
                                                Text(LapwingTheme.formatCompact(r.completionTokens ?? 0))
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: outputSpec), alignment: .trailing)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(cacheSpec) {
                                                Text((r.cachedTokens ?? 0) > 0 ? LapwingTheme.formatCompact(r.cachedTokens ?? 0) : "—")
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle((r.cachedTokens ?? 0) > 0 ? LapwingTheme.labelColor(LapwingTheme.sky, scheme) : LapwingTheme.mutedText(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: cacheSpec), alignment: .trailing)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(speedSpec) {
                                                Text(r.outputTPS.map { $0 > 0 ? String(format: "≈%.0f tok/s", $0) : "—" } ?? "—")
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: speedSpec), alignment: .trailing)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(ttftSpec) {
                                                Text(r.ttftMS.map { $0 > 0 ? formatCompactMS($0) : "—" } ?? "—")
                                                    .font(.system(size: 11, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logColumnStore.width(for: ttftSpec), alignment: .trailing)
                                                    .clipped()
                                            }

                                            if logColumnStore.isVisible(statusSpec) {
                                                StatusPill(
                                                    text: "\(r.statusCode ?? (ok ? 200 : 500))",
                                                    color: ok ? LapwingTheme.emerald : LapwingTheme.rose
                                                )
                                                .frame(width: logColumnStore.width(for: statusSpec), alignment: .trailing)
                                                .clipped()
                                            }
                                        }
                                        .padding(.horizontal, hPad)
                                        .padding(.vertical, 9)
                                        .background(inspectedLog?.id == r.id ? LapwingTheme.tint50(LapwingTheme.violet500, scheme) : Color.clear)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    Divider().background(LapwingTheme.border(scheme).opacity(0.4))
                                }
                            }
                        }
                        .streamRows(logRowStreamer, count: displayedLogs.count, signature: "logs-\(model.logsPage)")
                    }
                }
                .frame(width: w, alignment: .leading)
            }
        }
        .frame(height: max(220, CGFloat(min(max(displayedLogs.count, 1), 14)) * 38 + 42))
        .clipped()
    }

    private var logsPaginationFooter: some View {
        let totalPages = max(1, Int(ceil(Double(model.logsTotal) / 50.0)))
        let start = model.logsTotal == 0 ? 0 : (model.logsPage - 1) * 50 + 1
        let end = min(model.logsPage * 50, model.logsTotal)
        return VStack(spacing: 0) {
            Divider().background(LapwingTheme.borderSubtle(scheme))
            HStack {
                Text(model.t("logs.pagination_summary", fallback: "Showing \(start)–\(end) of \(model.logsTotal)")
                    .replacingOccurrences(of: "{{start}}", with: "\(start)")
                    .replacingOccurrences(of: "{{end}}", with: "\(end)")
                    .replacingOccurrences(of: "{{total}}", with: "\(model.logsTotal)")
                    .replacingOccurrences(of: "{{page}}", with: "\(model.logsPage)")
                    .replacingOccurrences(of: "{{totalPages}}", with: "\(totalPages)"))
                    .font(.system(size: 11.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .monospacedDigit()
                Spacer()
                HStack(spacing: 8) {
                    Button {
                        Task { await loadLogsOnly(page: max(1, model.logsPage - 1)) }
                    } label: {
                        Label(model.t("logs.btn_prev_page", fallback: "Previous"), systemImage: "chevron.left")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(model.logsPage <= 1)

                    Text("\(model.logsPage) / \(totalPages)")
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))

                    Button {
                        Task { await loadLogsOnly(page: min(totalPages, model.logsPage + 1)) }
                    } label: {
                        HStack(spacing: 4) {
                            Text(model.t("logs.btn_next_page", fallback: "Next"))
                            Image(systemName: "chevron.right").font(.system(size: 10))
                        }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(model.logsPage >= totalPages)
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
        }
    }

    // MARK: - Sortable 7-Column Clients (Agent/Harness), Providers & Models Tables

    private func statsTableHeader(tab: ListTab, cols: [TableColumnSpec], extra: CGFloat) -> some View {
        let nameSpec = uCol("name", in: cols)
        let reqSpec = uCol("requests", in: cols)
        let tokSpec = uCol("tokens", in: cols)
        let cacheSpec = uCol("cache", in: cols)
        let sucSpec = uCol("success", in: cols)
        let speedSpec = uCol("speed", in: cols)
        let ttftSpec = uCol("ttft", in: cols)

        return HStack(spacing: 10) {
            ResizableColumnHeaderCell(store: statsColumnStore, spec: nameSpec, alignment: .leading, extraWidth: extra) {
                sortHeaderFor(tab, nameSpec.title, field: .name, flex: true, alignment: .leading)
            }
            if statsColumnStore.isVisible(reqSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: reqSpec, alignment: .trailing) {
                    sortHeaderFor(tab, reqSpec.title, field: .requests, flex: true, alignment: .trailing)
                }
            }
            if statsColumnStore.isVisible(tokSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: tokSpec, alignment: .trailing) {
                    sortHeaderFor(tab, tokSpec.title, field: .totalTokens, flex: true, alignment: .trailing)
                }
            }
            if statsColumnStore.isVisible(cacheSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: cacheSpec, alignment: .trailing) {
                    sortHeaderFor(tab, cacheSpec.title, field: .cacheHitRate, flex: true, alignment: .trailing)
                }
            }
            if statsColumnStore.isVisible(sucSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: sucSpec, alignment: .trailing) {
                    sortHeaderFor(tab, sucSpec.title, field: .successRate, flex: true, alignment: .trailing)
                }
            }
            if statsColumnStore.isVisible(speedSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: speedSpec, alignment: .trailing) {
                    sortHeaderFor(tab, speedSpec.title, field: .avgTPS, flex: true, alignment: .trailing)
                }
            }
            if statsColumnStore.isVisible(ttftSpec) {
                ResizableColumnHeaderCell(store: statsColumnStore, spec: ttftSpec, alignment: .trailing) {
                    sortHeaderFor(tab, ttftSpec.title, field: .avgTTFT, flex: true, alignment: .trailing)
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(LapwingTheme.surface(scheme).opacity(0.65))
        .columnVisibilityMenu(store: statsColumnStore, columns: cols)
    }

    private var clientsTable: some View {
        let cols = statsColumns(nameTitle: model.t("logs.col_client", fallback: "Agent"))
        let contentWidth = statsColumnStore.totalWidth(for: cols, spacing: 10, horizontalPadding: 14)
        let nameSpec = uCol("name", in: cols)
        let rowCount = sortedClients.count

        return GeometryReader { geo in
            let w = max(geo.size.width, contentWidth)
            let extra = max(0, w - contentWidth)
            ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                VStack(spacing: 0) {
                    statsTableHeader(tab: .clients, cols: cols, extra: extra)
                    Divider().background(LapwingTheme.borderSubtle(scheme))

                    if sortedClients.isEmpty {
                        Text("No client metrics yet.").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.mutedText(scheme)).frame(maxWidth: .infinity, minHeight: 150)
                    } else {
                        ScrollView(.vertical) {
                            LazyVStack(spacing: 0) {
                                ForEach(statsRowStreamer.slice(sortedClients)) { c in
                                    Button {
                                        selectedClient = c.client
                                        listTab = .logs
                                        Task { await refreshData(page: 1) }
                                    } label: {
                                        HStack(spacing: 10) {
                                            HStack(spacing: 7) {
                                                Image(systemName: clientSymbol(for: c.client))
                                                    .font(.system(size: 12, weight: .semibold))
                                                    .foregroundStyle(LapwingTheme.violet500)
                                                    .frame(width: 18, height: 18)
                                                Text(c.client.isEmpty ? "Other" : c.client)
                                                    .font(.system(size: 12, weight: .semibold))
                                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                                    .lineLimit(1)
                                            }
                                            .frame(width: statsColumnStore.width(for: nameSpec) + extra, alignment: .leading)
                                            .clipped()
                                            statRowCells(
                                                cols: cols,
                                                requests: c.requests ?? 0,
                                                tokens: c.totalTokens ?? 0,
                                                cacheHit: c.cacheHitRate ?? 0,
                                                successRate: c.successRate ?? 0,
                                                avgTPS: c.avgTPS ?? 0,
                                                avgTTFT: c.avgTTFTMS ?? 0
                                            )
                                        }
                                        .padding(.horizontal, 14)
                                        .padding(.vertical, 10)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    .help(model.t("logs.tip_click_filter_client", fallback: "Filter logs for client {{name}}").replacingOccurrences(of: "{{name}}", with: c.client))
                                    Divider().background(LapwingTheme.border(scheme).opacity(0.4))
                                }
                            }
                        }
                        .streamRows(statsRowStreamer, count: sortedClients.count, signature: "clients")
                    }
                }
                .frame(width: w, alignment: .leading)
            }
        }
        .frame(height: rowCount == 0 ? 190 : CGFloat(min(rowCount, 14)) * 40 + 42)
        .clipped()
    }

    private func clientSymbol(for name: String) -> String {
        let lower = name.lowercased()
        if lower.contains("claude") { return "sparkles" }
        if lower.contains("codex") { return "terminal" }
        if lower.contains("opencode") { return "chevron.left.forwardslash.chevron.right" }
        if lower.contains("antigravity") || lower.contains("agy") { return "paperplane" }
        if lower.contains("hermes") { return "wind" }
        if lower.contains("openclaw") { return "pawprint" }
        if lower.contains("pi") { return "function" }
        return "app"
    }

    private var providersTable: some View {
        let cols = statsColumns(nameTitle: model.t("logs.col_provider", fallback: "Provider"))
        let contentWidth = statsColumnStore.totalWidth(for: cols, spacing: 10, horizontalPadding: 14)
        let nameSpec = uCol("name", in: cols)
        let rowCount = sortedProviders.count

        return GeometryReader { geo in
            let w = max(geo.size.width, contentWidth)
            let extra = max(0, w - contentWidth)
            ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                VStack(spacing: 0) {
                    statsTableHeader(tab: .providers, cols: cols, extra: extra)
                    Divider().background(LapwingTheme.borderSubtle(scheme))

                    if sortedProviders.isEmpty {
                        Text("No provider metrics yet.").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.mutedText(scheme)).frame(maxWidth: .infinity, minHeight: 150)
                    } else {
                        ScrollView(.vertical) {
                            LazyVStack(spacing: 0) {
                                ForEach(statsRowStreamer.slice(sortedProviders)) { p in
                                    Button {
                                        selectedProvider = p.provider
                                        listTab = .logs
                                        Task { await refreshData(page: 1) }
                                    } label: {
                                        HStack(spacing: 10) {
                                            HStack(spacing: 7) {
                                                ProviderGlyph(name: displayName(for: p.provider), type: p.provider, size: 18)
                                                Text(displayName(for: p.provider))
                                                    .font(.system(size: 12, weight: .semibold))
                                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                                    .lineLimit(1)
                                            }
                                            .frame(width: statsColumnStore.width(for: nameSpec) + extra, alignment: .leading)
                                            .clipped()
                                            statRowCells(
                                                cols: cols,
                                                requests: p.requests ?? 0,
                                                tokens: p.totalTokens ?? 0,
                                                cacheHit: p.cacheHitRate ?? 0,
                                                successRate: p.successRate ?? 0,
                                                avgTPS: p.avgTPS ?? 0,
                                                avgTTFT: p.avgTTFTMS ?? 0
                                            )
                                        }
                                        .padding(.horizontal, 14)
                                        .padding(.vertical, 10)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    Divider().background(LapwingTheme.border(scheme).opacity(0.4))
                                }
                            }
                        }
                        .streamRows(statsRowStreamer, count: sortedProviders.count, signature: "providers")
                    }
                }
                .frame(width: w, alignment: .leading)
            }
        }
        .frame(height: rowCount == 0 ? 190 : CGFloat(min(rowCount, 14)) * 40 + 42)
        .clipped()
    }

    private var modelsTable: some View {
        let cols = statsColumns(nameTitle: model.t("logs.col_model", fallback: "Model"))
        let contentWidth = statsColumnStore.totalWidth(for: cols, spacing: 10, horizontalPadding: 14)
        let nameSpec = uCol("name", in: cols)
        let rowCount = sortedModels.count

        return GeometryReader { geo in
            let w = max(geo.size.width, contentWidth)
            let extra = max(0, w - contentWidth)
            ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                VStack(spacing: 0) {
                    statsTableHeader(tab: .models, cols: cols, extra: extra)
                    Divider().background(LapwingTheme.borderSubtle(scheme))

                    if sortedModels.isEmpty {
                        Text("No model metrics yet.").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.mutedText(scheme)).frame(maxWidth: .infinity, minHeight: 150)
                    } else {
                        ScrollView(.vertical) {
                            LazyVStack(spacing: 0) {
                                ForEach(statsRowStreamer.slice(sortedModels)) { m in
                                    Button {
                                        selectedModel = m.model
                                        listTab = .logs
                                        Task { await refreshData(page: 1) }
                                    } label: {
                                        HStack(spacing: 10) {
                                            Text(m.model)
                                                .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                                .foregroundStyle(LapwingTheme.text900(scheme))
                                                .lineLimit(1)
                                                .frame(width: statsColumnStore.width(for: nameSpec) + extra, alignment: .leading)
                                                .clipped()
                                            statRowCells(
                                                cols: cols,
                                                requests: m.requests ?? 0,
                                                tokens: m.totalTokens ?? 0,
                                                cacheHit: m.cacheHitRate ?? 0,
                                                successRate: m.successRate ?? 0,
                                                avgTPS: m.avgTPS ?? 0,
                                                avgTTFT: m.avgTTFTMS ?? 0
                                            )
                                        }
                                        .padding(.horizontal, 14)
                                        .padding(.vertical, 10)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    Divider().background(LapwingTheme.border(scheme).opacity(0.4))
                                }
                            }
                        }
                        .streamRows(statsRowStreamer, count: sortedModels.count, signature: "models")
                    }
                }
                .frame(width: w, alignment: .leading)
            }
        }
        .frame(height: rowCount == 0 ? 190 : CGFloat(min(rowCount, 14)) * 40 + 42)
        .clipped()
    }

    @ViewBuilder
    private func statRowCells(cols: [TableColumnSpec], requests: Int, tokens: Int, cacheHit: Double, successRate: Double, avgTPS: Double, avgTTFT: Double) -> some View {
        let rateColor = successRate >= 95 ? LapwingTheme.emerald : (successRate >= 80 ? LapwingTheme.amber : LapwingTheme.rose)
        let reqSpec = uCol("requests", in: cols)
        let tokSpec = uCol("tokens", in: cols)
        let cacheSpec = uCol("cache", in: cols)
        let sucSpec = uCol("success", in: cols)
        let speedSpec = uCol("speed", in: cols)
        let ttftSpec = uCol("ttft", in: cols)

        if statsColumnStore.isVisible(reqSpec) {
            Text("\(requests.formatted())")
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: reqSpec), alignment: .trailing)
                .clipped()
        }
        if statsColumnStore.isVisible(tokSpec) {
            Text(LapwingTheme.formatCompact(tokens))
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: tokSpec), alignment: .trailing)
                .clipped()
        }
        if statsColumnStore.isVisible(cacheSpec) {
            Text(String(format: "%.1f%%", cacheHit))
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: cacheSpec), alignment: .trailing)
                .clipped()
        }
        if statsColumnStore.isVisible(sucSpec) {
            Text(String(format: "%.1f%%", successRate))
                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                .foregroundStyle(LapwingTheme.labelColor(rateColor, scheme))
                .padding(.horizontal, 7).padding(.vertical, 2.5)
                .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.tint50(rateColor, scheme)))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: sucSpec), alignment: .trailing)
                .clipped()
        }
        if statsColumnStore.isVisible(speedSpec) {
            Text(avgTPS > 0 ? String(format: "≈%.0f tok/s", avgTPS) : "—")
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: speedSpec), alignment: .trailing)
                .clipped()
        }
        if statsColumnStore.isVisible(ttftSpec) {
            Text(avgTTFT > 0 ? formatCompactMS(Int(avgTTFT.rounded())) : "—")
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(1)
                .frame(width: statsColumnStore.width(for: ttftSpec), alignment: .trailing)
                .clipped()
        }
    }

    private func sortHeader(_ title: String, field: SortField, isProvider: Bool, flex: Bool = false, width: CGFloat = 80, alignment: Alignment) -> some View {
        sortHeaderFor(isProvider ? .providers : .models, title, field: field, flex: flex, width: width, alignment: alignment)
    }

    private func sortHeaderFor(_ tab: ListTab, _ title: String, field: SortField, flex: Bool = false, width: CGFloat = 80, alignment: Alignment) -> some View {
        let active: Bool = {
            switch tab {
            case .clients: return clientSortField == field
            case .providers: return providerSortField == field
            default: return modelSortField == field
            }
        }()
        let desc: Bool = {
            switch tab {
            case .clients: return clientSortDesc
            case .providers: return providerSortDesc
            default: return modelSortDesc
            }
        }()
        return Button {
            switch tab {
            case .clients:
                if clientSortField == field { clientSortDesc.toggle() }
                else { clientSortField = field; clientSortDesc = true }
            case .providers:
                if providerSortField == field { providerSortDesc.toggle() }
                else { providerSortField = field; providerSortDesc = true }
            default:
                if modelSortField == field { modelSortDesc.toggle() }
                else { modelSortField = field; modelSortDesc = true }
            }
        } label: {
            HStack(spacing: 3) {
                if alignment == .trailing { Spacer(minLength: 0) }
                Text(title).lineLimit(1)
                Image(systemName: active ? (desc ? "arrow.down" : "arrow.up") : "arrow.up.arrow.down")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(active ? LapwingTheme.violet500 : LapwingTheme.mutedText(scheme).opacity(0.65))
                if alignment == .leading { Spacer(minLength: 0) }
            }
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
            .frame(maxWidth: flex ? .infinity : width, alignment: alignment)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    // MARK: - Request Details SlideOverDrawer (width: 560)

    private func requestDetailDrawer(_ r: RequestMetric) -> some View {
        let ok = r.success != false
        let uncachedIn = r.uncachedInputTokens ?? max(0, (r.promptTokens ?? 0) - (r.cachedTokens ?? 0))
        let outTok = r.completionTokens ?? 0
        let cachedTok = r.cachedTokens ?? 0
        let reasoningTok = r.reasoningTokens ?? 0

        return SlideOverDrawer(width: 560, onClose: { inspectedLog = nil }) {
            VStack(spacing: 0) {
                // Header
                HStack {
                    Text(model.t("logs.detail_title", fallback: "Request Details"))
                        .font(.system(size: 14.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Spacer()
                    Button { inspectedLog = nil } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 12.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 22)
                .padding(.vertical, 15)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    VStack(alignment: .leading, spacing: 11) {
                        detailRow("ID", "#\(r.id)", mono: true)
                        detailRow(model.t("logs.detail_time", fallback: "Timestamp"), formatLocalTimestamp(r.timestamp), mono: true)
                        HStack {
                            Text(model.t("logs.col_app", fallback: "App")).font(.system(size: 12)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            Spacer()
                            HStack(spacing: 6) {
                                ProviderGlyph(name: r.client ?? "gateway", type: r.client, size: 16)
                                Text(r.client ?? "gateway").font(.system(size: 12, weight: .semibold))
                            }
                        }
                        detailRow(model.t("logs.col_req_model", fallback: "Requested Model"), r.requestedModel ?? r.model ?? "-", mono: true)
                        detailRow(model.t("logs.col_actual_model", fallback: "Routed Model"), r.model ?? "-", mono: true)
                        detailRow(model.t("logs.col_provider", fallback: "Provider"), displayName(for: r.provider), mono: false)
                        HStack {
                            Text(model.t("logs.col_status", fallback: "Status")).font(.system(size: 12)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            Spacer()
                            StatusPill(
                                text: "\(ok ? model.t("logs.badge_success", fallback: "Success") : model.t("logs.badge_error", fallback: "Error")) (\(r.statusCode ?? (ok ? 200 : 500)))",
                                color: ok ? LapwingTheme.emerald : LapwingTheme.rose,
                                dot: true
                            )
                        }
                        detailRow(model.t("logs.detail_duration", fallback: "Duration"), r.durationMS.map { formatCompactMS($0) } ?? "—", mono: true)
                        detailRow(model.t("logs.col_ttft", fallback: "TTFT"), r.ttftMS.map { formatCompactMS($0) } ?? "—", mono: true)
                        detailRow(model.t("logs.col_speed", fallback: "Speed"), r.outputTPS.map { $0 > 0 ? String(format: "≈%.0f tok/s", $0) : "—" } ?? "—", mono: true)

                        Divider().background(LapwingTheme.borderSubtle(scheme)).padding(.vertical, 4)

                        // Token breakdown box
                        HStack {
                            Text(model.t("logs.token_count", fallback: "Tokens")).font(.system(size: 12, weight: .medium)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            Spacer()
                            Text(LapwingTheme.formatCompact(r.totalTokens ?? 0))
                                .font(.system(size: 13, weight: .bold, design: .monospaced))
                                .help("\((r.totalTokens ?? 0).formatted())")
                        }
                        VStack(spacing: 6) {
                            breakdownRow(model.t("logs.col_uncached_input", fallback: "New Input"), uncachedIn, compact: true)
                            breakdownRow(model.t("logs.col_output", fallback: "Output"), outTok, compact: true)
                            breakdownRow(model.t("logs.col_cached_hit", fallback: "Cache Hit"), cachedTok, compact: true)
                            if reasoningTok > 0 {
                                breakdownRow(model.t("logs.reasoning_tokens", fallback: "Reasoning"), reasoningTok, compact: true)
                            }
                        }
                        .padding(12)
                        .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 1))

                        // Fallback Attempts timeline (only when multiple attempts occurred)
                        if let attempts = r.attempts, attempts.count > 1 {
                            Divider().background(LapwingTheme.borderSubtle(scheme)).padding(.vertical, 4)
                            HStack {
                                Text(model.t("logs.attempts_title", fallback: "Fallback Attempts"))
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                Spacer()
                                Text(model.t("logs.attempts_count", fallback: "\(attempts.count) \(attempts.count == 1 ? "attempt" : "attempts")").replacingOccurrences(of: "{{count}}", with: "\(attempts.count)"))
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            VStack(spacing: 8) {
                                ForEach(Array(attempts.enumerated()), id: \.offset) { idx, att in
                                    let isOk = att.outcome == "ok" || att.success == true
                                    let badgeColor = isOk ? LapwingTheme.emerald : (att.outcome == "rate_limited" ? LapwingTheme.amber : LapwingTheme.rose)
                                    VStack(alignment: .leading, spacing: 5) {
                                        HStack(alignment: .top) {
                                            VStack(alignment: .leading, spacing: 2) {
                                                Text("#\(att.ordinal ?? idx + 1) \(displayName(for: att.provider))")
                                                    .font(.system(size: 11, weight: .semibold))
                                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                                Text(att.model ?? "-")
                                                    .font(.system(size: 11, weight: .bold, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                            }
                                            Spacer()
                                            HStack(spacing: 6) {
                                                StatusPill(
                                                    text: att.statusCode.map { "\((att.outcome ?? (isOk ? "ok" : "error"))) (\($0))" } ?? (att.outcome ?? (isOk ? "ok" : "error")),
                                                    color: badgeColor
                                                )
                                                Text(LapwingTheme.formatLatency(att.durationMS))
                                                    .font(.system(size: 10.5, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                            }
                                        }
                                        if let es = att.errorSummary, !es.isEmpty {
                                            Text(es)
                                                .font(.system(size: 10.5, design: .monospaced))
                                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                                .textSelection(.enabled)
                                        }
                                    }
                                    .padding(10)
                                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 1))
                                }
                            }
                        }

                        // Scrollable error box
                        if let err = r.errorMsg, !err.isEmpty {
                            VStack(alignment: .leading, spacing: 5) {
                                Text(model.t("logs.error_details", fallback: "Error Details"))
                                    .font(.system(size: 11.5, weight: .bold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                ScrollView {
                                    Text(err)
                                        .font(.system(size: 11, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .textSelection(.enabled)
                                }
                                .frame(maxHeight: 160)
                            }
                            .padding(12)
                            .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 1))
                        }
                    }
                    .padding(.horizontal, 22)
                    .padding(.vertical, 16)
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Footer Copy Request JSON
                HStack {
                    Spacer()
                    Button {
                        copyJSON(r)
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: copiedJSON ? "checkmark" : "doc.on.doc")
                                .font(.system(size: 12, weight: .semibold))
                            Text(copiedJSON ? model.t("common.copied", fallback: "Copied!") : model.t("logs.copy_json_detail", fallback: "Copy Request JSON"))
                                .font(.system(size: 12, weight: .semibold))
                        }
                        .foregroundStyle(LapwingTheme.labelColor(copiedJSON ? LapwingTheme.emerald : LapwingTheme.violet500, scheme))
                    }
                    .buttonStyle(.plain)
                    Spacer()
                }
                .padding(.vertical, 13)
                .background(LapwingTheme.surface(scheme).opacity(0.55))
            }
        }
    }

    private func detailRow(_ label: String, _ value: String, mono: Bool) -> some View {
        HStack(alignment: .top, spacing: 12) {
            Text(label)
                .font(.system(size: 12))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
            Spacer()
            Text(value)
                .font(mono ? .system(size: 11.5, weight: .medium, design: .monospaced) : .system(size: 12, weight: .medium))
                .foregroundStyle(LapwingTheme.text900(scheme))
                .multilineTextAlignment(.trailing)
                .textSelection(.enabled)
        }
    }

    private func localizedMetricTitle(_ metric: UsageMetric) -> String {
        switch metric {
        case .requests: return model.t("logs.kpi_requests", fallback: metric.title)
        case .tokens: return model.t("logs.kpi_tokens", fallback: metric.title)
        case .cache: return model.t("logs.kpi_cache_hit_rate", fallback: metric.title)
        case .success: return model.t("logs.kpi_success_rate", fallback: metric.title)
        }
    }

    // MARK: - Formatting

    private func formatCompactMS(_ ms: Int) -> String {
        if ms <= 0 { return "—" }
        if ms >= 1000 { return String(format: "%.1fs", Double(ms) / 1000.0) }
        return "\(ms)ms"
    }

    private func formatLocalTimestamp(_ iso: String?) -> String {
        guard let iso, !iso.isEmpty else { return "-" }
        let frac = ISO8601DateFormatter()
        frac.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        let sqliteUTC = DateFormatter()
        sqliteUTC.locale = Locale(identifier: "en_US_POSIX")
        sqliteUTC.timeZone = TimeZone(secondsFromGMT: 0)
        sqliteUTC.dateFormat = "yyyy-MM-dd HH:mm:ss"

        let parsed = frac.date(from: iso) ?? plain.date(from: iso) ?? sqliteUTC.date(from: iso)
        guard let date = parsed else { return iso }
        let local = DateFormatter()
        local.locale = .current
        local.timeZone = .current
        local.dateFormat = "yyyy-MM-dd HH:mm:ss"
        return local.string(from: date)
    }

    // MARK: - Actions

    private func refreshData(page: Int) async {
        let cFilter = selectedClient == "all" ? nil : selectedClient
        let pFilter = selectedProvider == "all" ? nil : selectedProvider
        let mFilter = selectedModel == "all" ? nil : selectedModel
        let modFilter = selectedModality == "all" ? nil : selectedModality
        let statusParams = resolvedStatusParams
        let kwRaw = debouncedSearch.trimmingCharacters(in: .whitespacesAndNewlines)
        let kw: String? = kwRaw.isEmpty ? nil : kwRaw

        async let a: LogsAnalyticsResponse? = try? model.admin.logsAnalytics(
            range: range,
            client: cFilter,
            provider: pFilter,
            model: mFilter,
            status: statusParams.status,
            statusCode: statusParams.statusCode,
            modality: modFilter,
            keyword: kw
        )
        async let l: Void = loadLogsOnly(page: page)
        let (analyticsResult, _) = await (a, l)
        if let analyticsResult {
            model.logsAnalytics = analyticsResult
        }
    }

    private func loadLogsOnly(page: Int) async {
        let cFilter = selectedClient == "all" ? nil : selectedClient
        let pFilter = selectedProvider == "all" ? nil : selectedProvider
        let mFilter = selectedModel == "all" ? nil : selectedModel
        let modFilter = selectedModality == "all" ? nil : selectedModality
        let statusParams = resolvedStatusParams
        let kwRaw = debouncedSearch.trimmingCharacters(in: .whitespacesAndNewlines)
        let kw: String? = kwRaw.isEmpty ? nil : kwRaw

        do {
            let result = try await model.admin.logs(
                page: max(1, page),
                pageSize: 50,
                client: cFilter,
                provider: pFilter,
                model: mFilter,
                status: statusParams.status,
                statusCode: statusParams.statusCode,
                modality: modFilter,
                range: range,
                keyword: kw
            )
            model.logs = result.items
            model.logsTotal = result.total
            model.logsPage = result.page
            model.endpointErrors.removeValue(forKey: "logs")
        } catch {
            model.endpointErrors["logs"] = error.localizedDescription
        }
    }

    private func confirmClearLogs() async {
        clearingLogs = true
        await model.clearLogs()
        clearingLogs = false
        clearConfirmOpen = false
        inspectedLog = nil
        await refreshData(page: 1)
    }

    private func copyJSON(_ r: RequestMetric) {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        if let data = try? encoder.encode(r), let str = String(data: data, encoding: .utf8) {
            model.copyToClipboard(str)
            copiedJSON = true
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
                copiedJSON = false
            }
        }
    }
}
