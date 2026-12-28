import Charts
import LapwingClient
import SwiftUI

struct OverviewView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    @State private var chartMetric: ChartMetricKind = .requests
    @State private var hoveredIndex: Int? = nil
    @State private var setupDismissed = false
    @State private var agentNudgeDismissed: Bool = UserDefaults.standard.bool(forKey: "lapwing.agent-nudge-dismissed")
    @State private var togglingAgents: Set<String> = []
    @State private var directConfirmAgent: AgentInfo? = nil
    @State private var expandedProviderError: String? = nil
    @State private var expandedLogError: Int? = nil
    @State private var unfreezingProvider: String? = nil
    @State private var copiedEndpoint = false
    @State private var copiedMCP = false
    @State private var quickVerifying = false
    @State private var isReloading = false
    @StateObject private var recentColumnStore = TableColumnStore(tableID: "overview_recent")
    @StateObject private var recentRowStreamer = TableRowStreamer(viewportCap: 20, stepDelayMs: 14)

    private var recentColumns: [TableColumnSpec] {
        [
            TableColumnSpec(id: "time", title: model.t("overview.th_time", fallback: "Time"), defaultWidth: 66, minWidth: 50, maxWidth: 160),
            TableColumnSpec(id: "model", title: model.t("overview.th_model", fallback: "Model"), defaultWidth: 180, minWidth: 110, maxWidth: 520, hideable: false),
            TableColumnSpec(id: "upstream", title: model.t("overview.th_upstream", fallback: "Upstream"), defaultWidth: 104, minWidth: 64, maxWidth: 260),
            TableColumnSpec(id: "status", title: model.t("overview.th_status", fallback: "Status"), defaultWidth: 68, minWidth: 52, maxWidth: 140),
            TableColumnSpec(id: "latency", title: model.t("overview.th_duration", fallback: "Latency"), defaultWidth: 66, minWidth: 50, maxWidth: 160),
        ]
    }

    private func rCol(_ id: String, in cols: [TableColumnSpec]) -> TableColumnSpec {
        cols.first(where: { $0.id == id }) ?? cols[0]
    }

    private enum ChartMetricKind: String, CaseIterable, Identifiable {
        case requests, tokens, cache, latency
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .requests: return "overview.tab_requests"
            case .tokens: return "overview.tab_tokens"
            case .cache: return "overview.tab_cache"
            case .latency: return "overview.tab_latency"
            }
        }
        var title: String {
            switch self {
            case .requests: return "Requests"
            case .tokens: return "Tokens"
            case .cache: return "Cache"
            case .latency: return "Latency"
            }
        }
        var color: Color {
            switch self {
            case .requests: return LapwingTheme.violet        // #7C3AED
            case .tokens: return LapwingTheme.indigo          // #6366F1
            case .cache: return LapwingTheme.sky600           // #0284C7
            case .latency: return LapwingTheme.amber          // #F59E0B
            }
        }
        var gradientTop: Color {
            switch self {
            case .requests: return LapwingTheme.violet500
            case .tokens: return Color(hex: 0x818CF8)
            case .cache: return Color(hex: 0x38BDF8)
            case .latency: return Color(hex: 0xFBBF24)
            }
        }
    }

    private var port: String {
        model.config?.listenPort ?? model.health?.port ?? model.config?.config.port ?? "8399"
    }

    private var endpointHost: String {
        let h = (model.config?.config.host ?? "").trimmingCharacters(in: .whitespaces)
        if h.isEmpty || h == "0.0.0.0" { return "127.0.0.1" }
        return h
    }

    private var gatewayEndpoint: String { "\(endpointHost):\(port)" }
    private var gatewayURL: String { "http://\(gatewayEndpoint)" }
    private var statusUnknown: Bool { model.health == nil && model.stats == nil }
    private var paused: Bool { model.health?.paused ?? model.stats?.paused ?? false }
    private var pendingRestart: Bool { model.health?.pendingRestart ?? model.config?.pendingRestart ?? false }

    private var providers: [ProviderRecord] { model.config?.config.providers ?? [] }

    private var activeProviderSet: Set<String>? {
        guard let list = model.config?.config.activeProviders else { return nil }
        return Set(list.map { $0.lowercased() })
    }

    private func isProviderActive(_ p: ProviderRecord) -> Bool {
        guard let set = activeProviderSet else { return true }
        return set.contains(p.name.lowercased())
    }

    private var activeProvidersCount: Int {
        guard !providers.isEmpty else { return model.stats?.upstreamCount ?? 0 }
        return providers.filter { isProviderActive($0) }.count
    }

    private var totalProvidersCount: Int {
        providers.isEmpty ? (model.stats?.upstreamCount ?? model.health?.providers ?? 0) : providers.count
    }

    private var verifiedModelsCount: Int {
        if let avail = model.stats?.availableModels { return avail }
        var unique = Set<String>()
        for p in providers where isProviderActive(p) {
            for m in p.models ?? [] {
                if let st = p.modelStatus?[m], st.available && st.disabled != true {
                    unique.insert(m)
                }
            }
        }
        return unique.count
    }

    private var modalityCounts: (chat: Int, image: Int, audio: Int, video: Int) {
        var chat = 0
        var image = 0
        var audio = 0
        var video = 0
        var seen = Set<String>()

        for p in providers where isProviderActive(p) {
            let base = (p.baseURL ?? "").trimmingCharacters(in: .whitespaces).lowercased()
            let isLocal = base.hasPrefix("http://127.0.0.1") || base.hasPrefix("http://localhost") || base.hasPrefix("http://[::1]")
            let hasCreds = isLocal
                || !(p.apiKey ?? "").trimmingCharacters(in: .whitespaces).isEmpty
                || !(p.credentialsJSON ?? "").trimmingCharacters(in: .whitespaces).isEmpty
            guard hasCreds else { continue }

            for m in p.models ?? [] {
                let st = p.modelStatus?[m]
                if st?.disabled == true { continue }
                let lower = m.lowercased()
                if seen.contains(lower) { continue }

                let cat = classifyModality(lower)
                switch cat {
                case .image:
                    let deprecated = st?.available == false && (st?.error ?? "").hasPrefix("cloud_deprecated:")
                    if !deprecated { image += 1; seen.insert(lower) }
                case .video:
                    let deprecated = st?.available == false && (st?.error ?? "").hasPrefix("cloud_deprecated:")
                    if !deprecated { video += 1; seen.insert(lower) }
                case .audio:
                    let deprecated = st?.available == false && (st?.error ?? "").hasPrefix("cloud_deprecated:")
                    if !deprecated { audio += 1; seen.insert(lower) }
                case .chat:
                    if st?.available == true { chat += 1; seen.insert(lower) }
                }
            }
        }
        // Fall back to mediaPools / stats when provider records don't carry full status maps.
        if chat == 0 { chat = model.health?.models ?? model.stats?.availableModels ?? 0 }
        if image == 0 { image = model.mediaPools?.image?.availableModels ?? 0 }
        if audio == 0 {
            audio = (model.mediaPools?.audioTTS?.availableModels ?? 0)
                + (model.mediaPools?.audioSTT?.availableModels ?? 0)
                + (model.mediaPools?.music?.availableModels ?? 0)
        }
        if video == 0 { video = model.mediaPools?.video?.availableModels ?? 0 }
        return (chat, image, audio, video)
    }

    private enum ModalityKind { case chat, image, audio, video }

    private func classifyModality(_ lower: String) -> ModalityKind {
        if lower.contains("imagen") || lower.contains("dall-e") || lower.contains("flux")
            || lower.contains("sdxl") || lower.contains("stable-diffusion")
            || lower.contains("seedream") || lower.contains("midjourney")
            || lower.contains("gpt-image") || lower.contains("ideogram")
            || lower.contains("recraft") || lower.contains("nano-banana") {
            return .image
        }
        if lower.contains("veo") || lower.contains("kling") || lower.contains("sora")
            || lower.contains("runway") || lower.contains("seedance") || lower.contains("happywan")
            || lower.contains("video") || lower.contains("hailuo") || lower.contains("luma") {
            return .video
        }
        if lower.contains("tts") || lower.contains("whisper") || lower.contains("suno")
            || lower.contains("lyria") || lower.contains("audio") || lower.contains("speech")
            || lower.contains("transcribe") || lower.contains("music") || lower.contains("elevenlabs") {
            return .audio
        }
        return .chat
    }

    private var setupActivityDone: Bool {
        (model.stats?.setupActivity?.clientSucceeded == true)
            || (model.stats?.setupActivity?.playgroundSucceeded == true)
    }

    private var proxyAgents: [AgentInfo] {
        let supported = model.agents.filter { $0.supportsProxy != false && $0.integrationMode != "config_only" }
        return supported.sorted { a, b in
            let score: (AgentInfo) -> Int = { ag in
                let isActive = ag.activeMode == "gateway" || ag.activeMode == "direct_provider" || (ag.activeMode == nil && ag.status == "configured")
                if isActive { return 2 }
                if ag.cliInstalled != false { return 1 }
                return 0
            }
            return score(a) > score(b)
        }
    }

    private var hasConnectedAgent: Bool {
        proxyAgents.contains { ag in
            ag.activeMode == "gateway" || ag.activeMode == "direct_provider" || (ag.activeMode == nil && ag.status == "configured")
        }
    }

    private var detectedUnconnectedAgent: AgentInfo? {
        guard !hasConnectedAgent else { return nil }
        return proxyAgents.first { $0.cliInstalled != false }
    }

    private var showEmptySetupCard: Bool {
        !setupDismissed && (model.stats?.totalRequests ?? 0) == 0 && providers.isEmpty && !setupActivityDone
    }

    private var showAgentNudge: Bool {
        !showEmptySetupCard
            && !agentNudgeDismissed
            && activeProvidersCount > 0
            && verifiedModelsCount > 0
            && detectedUnconnectedAgent != nil
    }

    var body: some View {
        ZStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    headerBar
                    mcpEndpointStrip

                    FrozenProvidersBannerView {
                        model.pendingAddProvider = true
                        model.selectedTab = .providers
                    }

                    if showEmptySetupCard {
                        setupOnboardingCard
                    } else if showAgentNudge, let agent = detectedUnconnectedAgent {
                        agentNudgeCard(agent)
                    } else if !paused && verifiedModelsCount == 0 && !providers.isEmpty {
                        needVerifyBanner
                    }

                    kpiGrid
                    middleRow
                    bottomRow
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 20)
                .frame(maxWidth: .infinity, alignment: .leading)
            }

            if let target = directConfirmAgent {
                CenteredModal(width: 440, onClose: { directConfirmAgent = nil }) {
                    ConfirmDialogView(
                        title: model.t("overview.confirm_overwrite_direct_title", fallback: "Switch from Direct Mode?"),
                        subtitle: target.name,
                        description: model.t(
                            "overview.confirm_overwrite_direct_desc",
                            fallback: "{{name}} is currently connected directly to {{provider}}. Connecting it to the OpenLapwing gateway will overwrite its connection fields (your original config remains archived)."
                        )
                        .replacingOccurrences(of: "{{name}}", with: target.name)
                        .replacingOccurrences(of: "{{provider}}", with: target.activeProvider ?? "an upstream provider"),
                        icon: "arrow.triangle.2.circlepath",
                        confirmLabel: model.t("overview.confirm_overwrite_direct_btn", fallback: "Switch to Gateway"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .warning,
                        onConfirm: {
                            let id = target.id
                            directConfirmAgent = nil
                            Task { await performToggleAgent(id: id, nextActive: true) }
                        },
                        onCancel: { directConfirmAgent = nil }
                    )
                }
            }
        }
        .task {
            // Keep Overview stats & chart fresh every 60s only while Overview is active.
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 60_000_000_000)
                if Task.isCancelled { break }
                if model.selectedTab == .overview {
                    async let s: Void = model.fetchStats()
                    async let c: Void = model.fetchChart(range: model.chartRange)
                    _ = await (s, c)
                }
            }
        }
    }

    // MARK: - 1. Header

    private var headerBar: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 3) {
                Text(model.t("overview.title", fallback: "Overview"))
                    .font(.system(size: 21, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("overview.subtitle", fallback: "Local unified AI gateway for Chat, Image, Audio, Video, MCP & Skills"))
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.text500(scheme))
                    .lineLimit(1)
            }
            Spacer(minLength: 12)
            HStack(spacing: 10) {
                statusCopyPill

                Button {
                    guard !isReloading else { return }
                    Task {
                        isReloading = true
                        await model.reloadGateway()
                        isReloading = false
                    }
                } label: {
                    HStack(spacing: 6) {
                        if isReloading {
                            ProgressView()
                                .controlSize(.mini)
                                .scaleEffect(0.85)
                        } else {
                            Image(systemName: "arrow.counterclockwise")
                                .font(.system(size: 11.5, weight: .semibold))
                        }
                        Text(isReloading ? model.t("common.loading", fallback: "Loading…") : model.t("overview.restart", fallback: "Reload Config"))
                            .lineLimit(1)
                    }
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                .disabled(isReloading)
                .fixedSize()

                Button {
                    Task { await model.togglePause() }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: paused ? "play.fill" : "power")
                            .font(.system(size: 11.5, weight: .semibold))
                        Text(paused ? model.t("overview.resume", fallback: "Resume") : model.t("overview.stop", fallback: "Pause"))
                            .lineLimit(1)
                    }
                }
                .buttonStyle(PrimaryVioletButtonStyle(color: paused ? LapwingTheme.emerald600 : LapwingTheme.violet))
                .fixedSize()
            }
        }
    }

    private var statusCopyPill: some View {
        let color: Color = statusUnknown
            ? LapwingTheme.text400(scheme)
            : (pendingRestart || paused ? LapwingTheme.amber : LapwingTheme.emerald)
        let label: String = statusUnknown
            ? model.t("overview.unknown_status", fallback: "Unknown")
            : (pendingRestart
                ? model.t("settings.runtime_pending_restart", fallback: "Restart Required")
                : (paused ? model.t("overview.paused_status", fallback: "Paused") : model.t("overview.running_status", fallback: "Running")))

        return Button {
            model.copyToClipboard(gatewayURL)
            copiedEndpoint = true
            Task {
                try? await Task.sleep(nanoseconds: 1_800_000_000)
                copiedEndpoint = false
            }
        } label: {
            HStack(spacing: 8) {
                HStack(spacing: 5) {
                    Circle()
                        .fill(color)
                        .frame(width: 7, height: 7)
                    Text(label)
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(color, scheme))
                        .lineLimit(1)
                }
                Rectangle()
                    .fill(LapwingTheme.tint200(color, scheme))
                    .frame(width: 1, height: 13)
                HStack(spacing: 5) {
                    Image(systemName: "dot.radiowaves.left.and.right")
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.labelColor(color, scheme))
                    Text(gatewayEndpoint)
                        .font(.system(size: 11, weight: .medium, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .lineLimit(1)
                    Image(systemName: copiedEndpoint ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 10))
                        .foregroundStyle(copiedEndpoint ? LapwingTheme.labelColor(LapwingTheme.emerald, scheme) : LapwingTheme.text400(scheme))
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(Capsule().fill(LapwingTheme.tint50(color, scheme)))
            .overlay(Capsule().strokeBorder(LapwingTheme.tint200(color, scheme), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .fixedSize()
        .help(model.t("overview.tip_copy_endpoint", fallback: "Click to copy {{url}}").replacingOccurrences(of: "{{url}}", with: gatewayURL))
    }

    // MARK: - 2. Quick MCP & Modality Strip

    private var mcpEndpointStrip: some View {
        let counts = modalityCounts
        return HStack(spacing: 10) {
            HStack(spacing: 8) {
                Text("MCP")
                    .font(.system(size: 10, weight: .bold))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))

                Text("\(gatewayURL)/mcp")
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text700(scheme))
                    .lineLimit(1)
                    .textSelection(.enabled)

                Button {
                    model.copyToClipboard("\(gatewayURL)/mcp")
                    copiedMCP = true
                    Task {
                        try? await Task.sleep(nanoseconds: 1_800_000_000)
                        copiedMCP = false
                    }
                } label: {
                    Image(systemName: copiedMCP ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 11))
                        .foregroundStyle(copiedMCP ? LapwingTheme.labelColor(LapwingTheme.emerald, scheme) : LapwingTheme.text400(scheme))
                        .padding(3)
                }
                .buttonStyle(.plain)
                .help("Copy MCP endpoint")

                Button {
                    model.selectedTab = .mcp
                } label: {
                    Text("\(model.t("multimodal.overview_setup_mcp", fallback: "Configure MCP")) →")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                }
                .buttonStyle(.plain)
                .fixedSize()
            }

            Spacer(minLength: 8)

            HStack(spacing: 6) {
                modalityButton(model.t("multimodal.mod_chat", fallback: "Chat"), counts.chat, color: LapwingTheme.text500(scheme), neutral: true) {
                    model.selectedTab = .models
                }
                modalityButton(model.t("multimodal.tab_image", fallback: "Image"), counts.image, color: LapwingTheme.emerald) {
                    model.pendingPlaygroundMode = "image"
                    model.selectedTab = .playground
                }
                modalityButton(model.t("multimodal.tab_audio", fallback: "Audio"), counts.audio, color: LapwingTheme.purple) {
                    model.pendingPlaygroundMode = "audio"
                    model.selectedTab = .playground
                }
                modalityButton(model.t("multimodal.tab_video", fallback: "Video"), counts.video, color: LapwingTheme.rose) {
                    model.pendingPlaygroundMode = "video"
                    model.selectedTab = .playground
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(LapwingTheme.panel(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    private func modalityButton(_ label: String, _ count: Int, color: Color, neutral: Bool = false, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 4) {
                Text("\(label) ·")
                    .font(.system(size: 10.5, weight: .medium))
                Text("\(count)")
                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
            }
            .foregroundStyle(neutral ? LapwingTheme.text700(scheme) : LapwingTheme.labelColor(color, scheme))
            .padding(.horizontal, 9)
            .padding(.vertical, 3.5)
            .background(Capsule().fill(neutral ? LapwingTheme.slate100(scheme) : LapwingTheme.tint50(color, scheme)))
            .overlay(Capsule().strokeBorder(neutral ? Color.clear : LapwingTheme.tint200(color, scheme), lineWidth: 0.75))
        }
        .buttonStyle(.plain)
        .fixedSize()
    }

    // MARK: - 3. Setup Card / Agent Nudge / Verify Banner

    private var setupOnboardingCard: some View {
        LapwingCard(padding: 22, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 16) {
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("setup.title", fallback: "Connect your first agent"))
                            .font(.system(size: 17, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        Text(model.t("setup.channel_paths_subtitle", fallback: "Add an upstream API key, run a quick test, then point your coding agent at OpenLapwing."))
                            .font(.system(size: 12))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                    }
                    Spacer()
                    Button(model.t("tour.skip", fallback: "Skip for now")) { setupDismissed = true }
                        .buttonStyle(.plain)
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }

                // 3-step indicator
                HStack(spacing: 14) {
                    setupStepBadge(number: 1, title: model.t("setup.step_channel", fallback: "Add provider key"), state: .current)
                    setupStepBadge(number: 2, title: model.t("setup.step_request", fallback: "Send test request"), state: .upcoming)
                    setupStepBadge(number: 3, title: model.t("setup.step_agent", fallback: "Connect agent"), state: .upcoming)
                }

                // Action card: I already have an API key
                Button {
                    model.pendingAddProvider = true
                    model.selectedTab = .providers
                } label: {
                    HStack(spacing: 14) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(LapwingTheme.violet)
                                .frame(width: 34, height: 34)
                            Image(systemName: "plus")
                                .font(.system(size: 15, weight: .bold))
                                .foregroundStyle(.white)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text(model.t("setup.path_own_key_title", fallback: "I already have an API key"))
                                .font(.system(size: 13.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                            Text(model.t("setup.path_own_key_desc", fallback: "Connect DeepSeek, Anthropic, OpenAI, OpenRouter, Gemini, Vertex AI, Groq, or any compatible endpoint."))
                                .font(.system(size: 11.5))
                                .foregroundStyle(LapwingTheme.text500(scheme))
                        }
                        Spacer()
                        HStack(spacing: 4) {
                            Text(model.t("setup.action_channel", fallback: "Add Provider"))
                                .font(.system(size: 12, weight: .semibold))
                            Image(systemName: "chevron.right")
                                .font(.system(size: 11, weight: .bold))
                        }
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    }
                    .padding(14)
                    .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 1))
                }
                .buttonStyle(.plain)

                HStack(spacing: 14) {
                    Button {
                        model.pendingSettingsSection = "storage"
                        model.selectedTab = .settings
                    } label: {
                        Label(model.t("setup.action_backup_import", fallback: "Import encrypted backup"), systemImage: "square.and.arrow.down")
                            .font(.system(size: 11.5, weight: .medium))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    private enum SetupStepState { case done, current, upcoming }

    private func setupStepBadge(number: Int, title: String, state: SetupStepState) -> some View {
        HStack(spacing: 8) {
            ZStack {
                Circle()
                    .fill(state == .current ? LapwingTheme.violet : (state == .done ? LapwingTheme.tint50(LapwingTheme.emerald, scheme) : LapwingTheme.slate100(scheme)))
                    .frame(width: 24, height: 24)
                if state == .done {
                    Image(systemName: "checkmark")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                } else {
                    Text("\(number)")
                        .font(.system(size: 11.5, weight: .bold))
                        .foregroundStyle(state == .current ? .white : LapwingTheme.text400(scheme))
                }
            }
            Text(title)
                .font(.system(size: 12, weight: state == .current ? .semibold : .medium))
                .foregroundStyle(state == .current ? LapwingTheme.text900(scheme) : LapwingTheme.text500(scheme))
                .lineLimit(1)
            Spacer(minLength: 0)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func agentNudgeCard(_ agent: AgentInfo) -> some View {
        LapwingCard(
            padding: 20,
            cornerRadius: 16,
            borderColor: LapwingTheme.tint200(LapwingTheme.emerald, scheme),
            fillColor: LapwingTheme.tint50(LapwingTheme.emerald, scheme)
        ) {
            VStack(alignment: .leading, spacing: 10) {
                Text(model.t("setup.nudge_title", fallback: "The gateway is live"))
                    .font(.system(size: 15.5, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(
                    model.t(
                        "setup.nudge_body",
                        fallback: "We detected {{agent}} on this machine — connect it and it will route through this gateway from now on."
                    )
                    .replacingOccurrences(of: "{{agent}}", with: agent.name)
                )
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.text700(scheme))
                HStack(spacing: 14) {
                    Button {
                        model.selectedTab = .agents
                    } label: {
                        HStack(spacing: 6) {
                            Text(model.t("setup.nudge_action", fallback: "Connect {{agent}}").replacingOccurrences(of: "{{agent}}", with: agent.name))
                            Image(systemName: "chevron.right")
                                .font(.system(size: 11, weight: .bold))
                        }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())

                    Button(model.t("setup.nudge_dismiss", fallback: "Not now")) {
                        agentNudgeDismissed = true
                        UserDefaults.standard.set(true, forKey: "lapwing.agent-nudge-dismissed")
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(LapwingTheme.text500(scheme))
                }
                .padding(.top, 2)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var needVerifyBanner: some View {
        let activeList = providers.filter { isProviderActive($0) }
        return LapwingCard(
            padding: 14,
            cornerRadius: 14,
            borderColor: LapwingTheme.tint200(LapwingTheme.amber, scheme),
            fillColor: LapwingTheme.tint50(LapwingTheme.amber, scheme)
        ) {
            HStack(spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: 9, style: .continuous)
                        .fill(LapwingTheme.tint100(LapwingTheme.amber, scheme))
                        .frame(width: 32, height: 32)
                    Image(systemName: "wifi")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(model.t("setup.banner_need_verify_title", fallback: "Verify an active upstream to start routing"))
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text(
                        model.t("setup.banner_need_verify_desc", fallback: "{{count}} enabled upstream(s) have no verified models yet.")
                            .replacingOccurrences(of: "{{count}}", with: "\(activeList.count)")
                    )
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                }
                Spacer()
                Button {
                    Task { await verifyActiveProviders(activeList) }
                } label: {
                    HStack(spacing: 5) {
                        if quickVerifying { ProgressView().controlSize(.mini).scaleEffect(0.8) }
                        else { Image(systemName: "wifi").font(.system(size: 11)) }
                        Text(quickVerifying ? model.t("common.testing", fallback: "Testing…") : model.t("setup.action_verify_now", fallback: "Verify now"))
                    }
                }
                .buttonStyle(PrimaryVioletButtonStyle())
                .disabled(quickVerifying || activeList.isEmpty)

                Button(model.t("setup.action_existing_channels", fallback: "Open Providers")) {
                    model.pendingProviderName = activeList.first?.name
                    model.selectedTab = .providers
                }
                .buttonStyle(SecondaryGhostButtonStyle())
            }
        }
    }

    // MARK: - 4. Six KPI Cards

    private var kpiGrid: some View {
        let stats = model.stats
        let availModels = verifiedModelsCount
        let reqToday = stats?.requestsToday ?? stats?.totalRequests ?? 0
        let reqTotal = stats?.totalRequests ?? reqToday
        let gwCount = stats?.gatewayRequests
        let hasSessionLogs = gwCount != nil && reqTotal > (gwCount ?? 0)
        let reqBadge = hasSessionLogs
            ? model.t("overview.badge_gateway_calls", fallback: "GW {{count}}").replacingOccurrences(of: "{{count}}", with: LapwingTheme.formatCompact(gwCount ?? 0))
            : model.t("overview.recorded_calls", fallback: "Total {{total}}").replacingOccurrences(of: "{{total}}", with: formatNumber(reqTotal))

        let tokToday = stats?.tokensToday ?? stats?.totalTokens ?? 0
        let promptToday = stats?.promptTokensToday ?? 0
        let cachedToday = stats?.cachedTokensToday ?? 0
        let cacheRate: String = {
            if promptToday > 0 {
                return String(format: "%.1f%%", min(100, (Double(cachedToday) * 100.0) / Double(promptToday)))
            }
            if let cr = stats?.cacheHitRate {
                return String(format: "%.1f%%", min(100, cr))
            }
            return "—"
        }()
        let cacheBadge = cachedToday > 0 ? LapwingTheme.formatCompact(cachedToday) : model.t("overview.badge_no_cache", fallback: "No hits")
        let avgLat = stats?.avgDurationMS ?? stats?.avgLatencyMS ?? 0
        let noProviders = model.config != nil && totalProvidersCount == 0
        let sr = stats?.successRate // Already 0..100 percentage! Do NOT multiply by 100.

        return HStack(spacing: 11) {
            kpiCard(
                icon: "square.stack.3d.up",
                iconColor: LapwingTheme.sky,
                title: model.t("overview.upstreams_and_models", fallback: "Upstreams & Models"),
                valuePrimary: "\(activeProvidersCount)",
                valueSuffix: "/\(totalProvidersCount)",
                badge: model.t("overview.badge_models", fallback: "{{count}} models").replacingOccurrences(of: "{{count}}", with: "\(availModels)"),
                badgeColor: LapwingTheme.emerald,
                tooltip: "\(activeProvidersCount) enabled of \(totalProvidersCount) total upstreams · \(availModels) verified models"
            )

            kpiCard(
                icon: "bubble.left",
                iconColor: LapwingTheme.sky,
                title: model.t("overview.today_requests", fallback: "Today Requests"),
                valuePrimary: formatNumber(reqToday),
                badge: reqBadge,
                badgeColor: LapwingTheme.text500(scheme),
                neutralBadge: true,
                tooltip: hasSessionLogs
                    ? "Today: \(reqToday) · Gateway calls: \(gwCount ?? 0) · Total recorded: \(reqTotal)"
                    : "Total recorded requests: \(reqTotal)"
            )

            kpiCard(
                icon: "cylinder.split.1x2",
                iconColor: LapwingTheme.violet500,
                title: model.t("overview.today_tokens", fallback: "Today Tokens"),
                valuePrimary: LapwingTheme.formatCompact(tokToday),
                badge: model.t("overview.tab_tokens", fallback: "Tokens"),
                badgeColor: LapwingTheme.text500(scheme),
                neutralBadge: true,
                tooltip: "Total tokens processed today: \(formatNumber(tokToday))"
            )

            kpiCard(
                icon: "sparkles",
                iconColor: LapwingTheme.sky,
                title: model.t("overview.cache_hit_rate", fallback: "Cache Hit Rate"),
                valuePrimary: cacheRate,
                badge: cacheBadge,
                badgeColor: cachedToday > 0 ? LapwingTheme.sky : LapwingTheme.text400(scheme),
                neutralBadge: cachedToday == 0,
                tooltip: model.t("overview.cache_definition", fallback: "Cached prompt tokens divided by total prompt tokens today")
            )

            kpiCard(
                icon: "bolt",
                iconColor: LapwingTheme.amber,
                title: model.t("overview.avg_latency", fallback: "Avg Latency"),
                valuePrimary: avgLat > 0 ? LapwingTheme.formatLatency(avgLat) : "—",
                badge: model.t("overview.badge_avg", fallback: "Avg"),
                badgeColor: LapwingTheme.amber,
                tooltip: "Average request duration across recent calls"
            )

            // Success Rate (with clickable + Unconfigured when 0 providers)
            LapwingCard(padding: 13, cornerRadius: 16) {
                VStack(alignment: .leading, spacing: 11) {
                    HStack(spacing: 5) {
                        Image(systemName: "checkmark.shield")
                            .font(.system(size: 12.5))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                        Text(model.t("overview.success_rate", fallback: "Success Rate"))
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .lineLimit(1)
                            .minimumScaleFactor(0.85)
                    }
                    if noProviders {
                        HStack(alignment: .center, spacing: 6) {
                            Text("-")
                                .font(.system(size: 19, weight: .bold))
                                .foregroundStyle(LapwingTheme.text400(scheme))
                            Spacer(minLength: 2)
                            Button {
                                model.pendingAddProvider = true
                                model.selectedTab = .providers
                            } label: {
                                HStack(spacing: 2) {
                                    Image(systemName: "plus").font(.system(size: 8.5, weight: .bold))
                                    Text(model.t("overview.status_unconfigured", fallback: "Unconfigured")).font(.system(size: 9.5, weight: .semibold))
                                }
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 3)
                                .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))
                            }
                            .buttonStyle(.plain)
                            .fixedSize()
                        }
                    } else if let rate = sr, (stats?.totalRequests ?? 0) > 0 {
                        let healthy = rate >= 90
                        let color = healthy ? LapwingTheme.emerald : LapwingTheme.rose
                        HStack(alignment: .firstTextBaseline, spacing: 4) {
                            Text(String(format: "%.1f%%", rate))
                                .font(.system(size: 19, weight: .bold))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .lineLimit(1)
                                .minimumScaleFactor(0.75)
                            Spacer(minLength: 2)
                            Text(healthy ? model.t("overview.status_healthy", fallback: "Healthy") : model.t("overview.status_warning", fallback: "Warning"))
                                .font(.system(size: 9.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.labelColor(color, scheme))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2.5)
                                .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.tint50(color, scheme)))
                                .lineLimit(1)
                                .fixedSize()
                        }
                    } else {
                        Text(model.t("overview.no_requests", fallback: "No requests"))
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                            .frame(height: 24, alignment: .leading)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxWidth: .infinity)
            .help("Percentage of requests completed without errors")
        }
    }

    private func kpiCard(
        icon: String,
        iconColor: Color,
        title: String,
        valuePrimary: String,
        valueSuffix: String? = nil,
        badge: String,
        badgeColor: Color,
        neutralBadge: Bool = false,
        tooltip: String
    ) -> some View {
        LapwingCard(padding: 13, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 11) {
                HStack(spacing: 5) {
                    Image(systemName: icon)
                        .font(.system(size: 12.5))
                        .foregroundStyle(LapwingTheme.labelColor(iconColor, scheme))
                    Text(title)
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .lineLimit(1)
                        .minimumScaleFactor(0.82)
                }
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    HStack(alignment: .firstTextBaseline, spacing: 0) {
                        Text(valuePrimary)
                            .font(.system(size: 19, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                            .lineLimit(1)
                            .minimumScaleFactor(0.75)
                        if let valueSuffix {
                            Text(valueSuffix)
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(LapwingTheme.text400(scheme))
                                .lineLimit(1)
                        }
                    }
                    Spacer(minLength: 2)
                    Text(badge)
                        .font(.system(size: 9.5, weight: .semibold))
                        .foregroundStyle(neutralBadge ? LapwingTheme.text500(scheme) : LapwingTheme.labelColor(badgeColor, scheme))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2.5)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(neutralBadge ? LapwingTheme.slate100(scheme) : LapwingTheme.tint50(badgeColor, scheme))
                        )
                        .lineLimit(1)
                        .fixedSize()
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(maxWidth: .infinity)
        .help(tooltip)
    }

    // MARK: - 5. Middle Row (8:4 split)

    private var middleRow: some View {
        GeometryReader { geo in
            let spacing: CGFloat = 14
            let usable = max(0, geo.size.width - spacing)
            let chartWidth = usable * (8.0 / 12.0)
            let agentsWidth = usable * (4.0 / 12.0)

            HStack(alignment: .top, spacing: spacing) {
                trafficChartCard
                    .frame(width: chartWidth)
                connectedAgentsCard
                    .frame(width: agentsWidth)
            }
        }
        .frame(height: 298)
    }

    private struct ChartSeriesPoint: Identifiable {
        let index: Int
        let label: String
        let value: Double
        var id: Int { index }
    }

    private var chartSeriesPoints: [ChartSeriesPoint] {
        let raw = model.chart?.points ?? []
        return raw.enumerated().map { idx, pt in
            let lbl = pt.label ?? pt.time ?? "\(idx)"
            return ChartSeriesPoint(index: idx, label: lbl, value: metricValue(pt))
        }
    }

    private func metricValue(_ pt: ChartPoint) -> Double {
        switch chartMetric {
        case .requests:
            return Double(pt.totalCalls ?? pt.requests ?? 0)
        case .tokens:
            return Double(pt.totalTokens ?? pt.tokens ?? 0)
        case .cache:
            let prompt = pt.promptTokens ?? 0
            let cached = pt.cachedTokens ?? 0
            if prompt <= 0 || cached <= 0 { return 0 }
            return min(100, (Double(cached) / Double(prompt)) * 100.0)
        case .latency:
            if let timed = pt.timedCalls, timed > 0, let sum = pt.durationSumMS {
                return Double(sum) / Double(timed) / 1000.0
            }
            return Double(pt.avgLatencyMS ?? 0) / 1000.0
        }
    }

    private func formatTooltipValue(_ val: Double) -> String {
        switch chartMetric {
        case .requests:
            return model.t("overview.trend_tooltip", fallback: "Requests: {{count}}")
                .replacingOccurrences(of: "{{count}}", with: formatNumber(Int(val.rounded())))
        case .tokens:
            let display = val >= 1000 ? String(format: "%.1fk", val / 1000.0) : "\(Int(val.rounded()))"
            return model.t("overview.trend_tooltip_token", fallback: "Tokens: {{count}}")
                .replacingOccurrences(of: "{{count}}", with: display)
        case .cache:
            return model.t("overview.trend_tooltip_cache", fallback: "Cache: {{rate}}")
                .replacingOccurrences(of: "{{rate}}", with: String(format: "%.1f%%", val))
        case .latency:
            return model.t("overview.trend_tooltip_latency", fallback: "Latency: {{count}}")
                .replacingOccurrences(of: "{{count}}", with: String(format: "%.2fs", val))
        }
    }

    private func formatYAxisValue(_ val: Double) -> String {
        switch chartMetric {
        case .requests: return "\(Int(val.rounded()))"
        case .tokens: return val >= 1000 ? String(format: "%.0fk", val / 1000.0) : "\(Int(val.rounded()))"
        case .cache: return "\(Int(val.rounded()))%"
        case .latency: return String(format: "%.1fs", val)
        }
    }

    private var trafficChartCard: some View {
        let series = chartSeriesPoints
        let peakCalls = (model.chart?.points ?? []).map { $0.totalCalls ?? $0.requests ?? 0 }.max() ?? 0
        let totalCalls = (model.chart?.points ?? []).reduce(0) { $0 + ($1.totalCalls ?? $1.requests ?? 0) }
        let peakIdx: Int = {
            guard !series.isEmpty else { return 0 }
            var best = series.count - 1
            var bestVal: Double = 0
            for p in series where p.value > bestVal {
                bestVal = p.value
                best = p.index
            }
            return best
        }()
        let activeIdx = hoveredIndex.flatMap { $0 >= 0 && $0 < series.count ? $0 : nil } ?? peakIdx
        let activePoint = series.isEmpty ? nil : series[activeIdx]
        let maxVal: Double = {
            if chartMetric == .cache { return 100 }
            let m = series.map(\.value).max() ?? 0
            if chartMetric == .tokens { return max(1000, m * 1.25) }
            if chartMetric == .latency { return max(1.0, m * 1.3) }
            return max(10, ceil(m * 1.25))
        }()

        return LapwingCard(padding: 16, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 10) {
                // Row 1: Title + Range switcher
                HStack(spacing: 8) {
                    Image(systemName: "chart.bar.xaxis")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    Text(model.t("overview.gateway_traffic", fallback: "Gateway traffic"))
                        .font(.system(size: 13.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text("· \(model.chartRange == "24h" ? model.t("overview.hourly_calls", fallback: "Requests per hour") : model.t("overview.daily_calls", fallback: "Requests per day"))")
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                    Spacer()
                    HStack(spacing: 2) {
                        rangePill("24h", model.t("overview.range_24h", fallback: "Past 24 Hours"))
                        rangePill("7d", model.t("overview.range_7d", fallback: "Past 7 Days"))
                        rangePill("30d", model.t("overview.range_30d", fallback: "Past 30 Days"))
                    }
                    .padding(3)
                    .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.slate100(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))
                }

                // Row 2: Peak pill + 4 colored metric tabs
                HStack(spacing: 8) {
                    if totalCalls > 0 {
                        Text(model.t("overview.peak_calls", fallback: "Peak {{count}}").replacingOccurrences(of: "{{count}}", with: formatNumber(peakCalls)))
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3.5)
                            .background(RoundedRectangle(cornerRadius: 7, style: .continuous).fill(LapwingTheme.slate100(scheme)))
                    }
                    HStack(spacing: 2) {
                        ForEach(ChartMetricKind.allCases) { kind in
                            let selected = chartMetric == kind
                            Button(model.t(kind.localizedKey, fallback: kind.title)) {
                                withAnimation(.easeInOut(duration: 0.16)) { chartMetric = kind }
                            }
                            .buttonStyle(.plain)
                            .font(.system(size: 11, weight: selected ? .semibold : .medium))
                            .foregroundStyle(selected ? .white : LapwingTheme.text500(scheme))
                            .padding(.horizontal, 10)
                            .padding(.vertical, 3.5)
                            .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(selected ? kind.color : Color.clear))
                        }
                    }
                    .padding(3)
                    .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.slate100(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))
                    Spacer()
                }

                // Chart canvas
                if series.isEmpty || totalCalls == 0 {
                    VStack(spacing: 6) {
                        Image(systemName: "waveform.path.ecg")
                            .font(.system(size: 22))
                            .foregroundStyle(LapwingTheme.text400(scheme).opacity(0.6))
                        Text(model.t("overview.no_gateway_calls", fallback: "No gateway requests recorded in this range yet."))
                            .font(.system(size: 12))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    Chart {
                        ForEach(series) { pt in
                            AreaMark(
                                x: .value("Index", pt.index),
                                y: .value(chartMetric.title, pt.value)
                            )
                            .interpolationMethod(.catmullRom)
                            .foregroundStyle(
                                LinearGradient(
                                    colors: [chartMetric.gradientTop.opacity(0.28), chartMetric.gradientTop.opacity(0.0)],
                                    startPoint: .top,
                                    endPoint: .bottom
                                )
                            )

                            LineMark(
                                x: .value("Index", pt.index),
                                y: .value(chartMetric.title, pt.value)
                            )
                            .interpolationMethod(.catmullRom)
                            .foregroundStyle(chartMetric.color)
                            .lineStyle(StrokeStyle(lineWidth: 2.5, lineCap: .round))
                        }

                        if let ap = activePoint {
                            if hoveredIndex != nil {
                                RuleMark(x: .value("Active", ap.index))
                                    .foregroundStyle(chartMetric.color.opacity(0.45))
                                    .lineStyle(StrokeStyle(lineWidth: 1.25, dash: [4, 4]))
                            }
                            PointMark(
                                x: .value("Active", ap.index),
                                y: .value(chartMetric.title, ap.value)
                            )
                            .symbolSize(52)
                            .foregroundStyle(chartMetric.color)
                            .annotation(position: .top, spacing: 8, overflowResolution: .init(x: .fit(to: .chart), y: .fit(to: .chart))) {
                                chartTooltip(label: ap.label, value: formatTooltipValue(ap.value))
                            }
                        }
                    }
                    .chartYScale(domain: 0...maxVal)
                    .chartXAxis {
                        let indices = xAxisTickIndices(count: series.count)
                        AxisMarks(values: indices) { val in
                            AxisValueLabel {
                                if let i = val.as(Int.self), i >= 0, i < series.count {
                                    Text(series[i].label)
                                        .font(.system(size: 10, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.text400(scheme))
                                }
                            }
                        }
                    }
                    .chartYAxis {
                        AxisMarks(position: .leading, values: .automatic(desiredCount: 4)) { val in
                            AxisGridLine(stroke: StrokeStyle(lineWidth: 0.75, dash: [4, 4]))
                                .foregroundStyle(LapwingTheme.borderSubtle(scheme))
                            AxisValueLabel {
                                if let d = val.as(Double.self) {
                                    Text(formatYAxisValue(d))
                                        .font(.system(size: 10, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.text400(scheme))
                                }
                            }
                        }
                    }
                    .chartOverlay { proxy in
                        GeometryReader { g in
                            Rectangle()
                                .fill(Color.clear)
                                .contentShape(Rectangle())
                                .onContinuousHover { phase in
                                    switch phase {
                                    case .active(let loc):
                                        guard let plotFrame = proxy.plotFrame else { return }
                                        let rect = g[plotFrame]
                                        let x = loc.x - rect.origin.x
                                        if x >= 0, x <= rect.width,
                                           let idx: Double = proxy.value(atX: x) {
                                            let rounded = Int(idx.rounded())
                                            hoveredIndex = max(0, min(series.count - 1, rounded))
                                        }
                                    case .ended:
                                        hoveredIndex = nil
                                    }
                                }
                        }
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        }
        .frame(maxHeight: .infinity)
    }

    private func chartTooltip(label: String, value: String) -> some View {
        VStack(spacing: 1) {
            Text(label)
                .font(.system(size: 9.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.text400(scheme))
            Text(value)
                .font(.system(size: 11.5, weight: .bold))
                .foregroundStyle(LapwingTheme.text900(scheme))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.panel(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        .shadow(color: .black.opacity(0.24), radius: 8, x: 0, y: 3)
        .fixedSize()
    }

    private func xAxisTickIndices(count: Int) -> [Int] {
        guard count > 0 else { return [] }
        if count <= 7 { return Array(0..<count) }
        let labelCount = 7
        let step = Double(count - 1) / Double(labelCount - 1)
        var res: [Int] = []
        for i in 0..<labelCount {
            let idx = min(count - 1, Int((Double(i) * step).rounded()))
            if res.last != idx { res.append(idx) }
        }
        return res
    }

    private func rangePill(_ value: String, _ title: String) -> some View {
        let active = model.chartRange == value
        return Button(title) {
            hoveredIndex = nil
            Task { await model.fetchChart(range: value) }
        }
        .buttonStyle(.plain)
        .font(.system(size: 10.5, weight: active ? .semibold : .medium))
        .foregroundStyle(active ? LapwingTheme.activeNavFG(scheme) : LapwingTheme.text500(scheme))
        .padding(.horizontal, 8)
        .padding(.vertical, 3.5)
        .background(RoundedRectangle(cornerRadius: 7, style: .continuous).fill(active ? LapwingTheme.panel(scheme) : Color.clear))
        .lineLimit(1)
        .fixedSize()
    }

    private var connectedAgentsCard: some View {
        let all = proxyAgents
        let installedCount = all.filter { $0.cliInstalled != false }.count
        let connectedCount = all.filter {
            $0.cliInstalled != false && ($0.activeMode == "gateway" || $0.activeMode == "direct_provider" || ($0.activeMode == nil && $0.status == "configured"))
        }.count
        let maxVisible = 5
        let visible = Array(all.prefix(maxVisible))
        let hiddenCount = max(0, all.count - visible.count)

        return LapwingCard(padding: 16, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "square.stack.3d.up")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    Text("\(model.t("overview.connected_agents", fallback: "Connected Agents")) (\(connectedCount)/\(installedCount > 0 ? installedCount : all.count))")
                        .font(.system(size: 13, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                        .lineLimit(1)
                    Spacer()
                    Button {
                        model.selectedTab = .agents
                    } label: {
                        Text("\(model.t("overview.manage", fallback: "Manage")) >")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    }
                    .buttonStyle(.plain)
                    .fixedSize()
                }

                if all.isEmpty {
                    Button {
                        model.selectedTab = .agents
                    } label: {
                        Text(model.t("overview.detect_agents", fallback: "Detect local coding agents"))
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                            .background(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4])))
                    }
                    .buttonStyle(.plain)
                } else {
                    VStack(spacing: 7) {
                        ForEach(visible) { ag in
                            agentCompactRow(ag)
                        }
                    }
                    Spacer(minLength: 0)
                    if hiddenCount > 0 {
                        Button {
                            model.selectedTab = .agents
                        } label: {
                            HStack(spacing: 4) {
                                Text(
                                    model.t("overview.more_agents", fallback: "View all {{total}} Agents ({{hidden}} more)")
                                        .replacingOccurrences(of: "{{total}}", with: "\(all.count)")
                                        .replacingOccurrences(of: "{{hidden}}", with: "\(hiddenCount)")
                                )
                                Image(systemName: "chevron.right").font(.system(size: 10, weight: .semibold))
                            }
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 7)
                            .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.6)))
                            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4])))
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        }
        .frame(maxHeight: .infinity)
    }

    private func agentCompactRow(_ ag: AgentInfo) -> some View {
        let installed = ag.cliInstalled != false
        let isGateway = ag.activeMode == "gateway" || (ag.activeMode == nil && ag.status == "configured")
        let isDirect = !isGateway && ag.activeMode == "direct_provider"
        let isActive = isGateway || isDirect
        let isBusy = togglingAgents.contains(ag.id)

        return HStack(spacing: 9) {
            ProviderGlyph(name: ag.name, type: ag.id, size: 24)
                .opacity(installed ? 1 : 0.45)
                .saturation(installed ? 1 : 0)

            Text(ag.name)
                .font(.system(size: 12, weight: .bold))
                .foregroundStyle(installed ? LapwingTheme.text900(scheme) : LapwingTheme.text400(scheme))
                .lineLimit(1)

            Spacer(minLength: 4)

            if !installed {
                Button(model.t("agents.btn_install", fallback: "Install")) {
                    model.selectedTab = .agents
                }
                .buttonStyle(.plain)
                .font(.system(size: 10.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.text500(scheme))
                .padding(.horizontal, 9)
                .padding(.vertical, 3.5)
                .background(RoundedRectangle(cornerRadius: 7, style: .continuous).fill(LapwingTheme.slate100(scheme)))
                .fixedSize()
            } else {
                let statusColor: Color = isDirect ? LapwingTheme.sky : (isGateway ? LapwingTheme.emerald : LapwingTheme.text400(scheme))
                let statusText = isDirect
                    ? model.t("overview.agent_direct", fallback: "Direct")
                    : (isGateway ? model.t("overview.agent_connected", fallback: "Connected") : model.t("overview.status_unconnected", fallback: "Disconnected"))

                HStack(spacing: 4) {
                    Circle().fill(statusColor).frame(width: 5.5, height: 5.5)
                    Text(statusText)
                        .font(.system(size: 10.5, weight: .medium))
                        .foregroundStyle(isDirect || isGateway ? LapwingTheme.labelColor(statusColor, scheme) : LapwingTheme.text400(scheme))
                        .lineLimit(1)
                }
                .fixedSize()

                LapwingSwitch(
                    isOn: Binding(
                        get: { isActive },
                        set: { nextVal in
                            if isBusy { return }
                            if nextVal && isDirect {
                                directConfirmAgent = ag
                            } else {
                                Task { await performToggleAgent(id: ag.id, nextActive: nextVal) }
                            }
                        }
                    ),
                    activeColor: isDirect ? LapwingTheme.sky : LapwingTheme.emerald,
                    disabled: isBusy,
                    width: 32,
                    height: 18
                )
            }
        }
        .padding(.horizontal, 9)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .fill(installed ? LapwingTheme.surface(scheme).opacity(0.6) : LapwingTheme.surface(scheme).opacity(0.35))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .strokeBorder(
                    installed ? LapwingTheme.borderSubtle(scheme) : LapwingTheme.border(scheme),
                    style: installed ? StrokeStyle(lineWidth: 1) : StrokeStyle(lineWidth: 1, dash: [4])
                )
        )
    }

    // MARK: - 6. Bottom Row (2 equal columns)

    private var bottomRow: some View {
        HStack(alignment: .top, spacing: 14) {
            upstreamRoutesCard
                .frame(maxWidth: .infinity, alignment: .top)
            recentRequestsCard
                .frame(maxWidth: .infinity, alignment: .top)
        }
    }

    private var upstreamRoutesCard: some View {
        let activeList = model.config?.config.activeProviders
        let enriched: [(p: ProviderRecord, activeIdx: Int, isActive: Bool, stat: ProviderHealthSummary?, rank: Int)] = providers.enumerated().map { idx, p in
            let lower = p.name.lowercased()
            let activeIdx: Int
            let active: Bool
            if let list = activeList {
                activeIdx = list.firstIndex { $0.lowercased() == lower } ?? -1
                active = activeIdx != -1
            } else {
                activeIdx = idx
                active = true
            }
            let stat = model.stats?.providers?.first { $0.name == p.name }
            let degraded = stat?.status == "degraded" || stat?.status == "offline" || stat?.status == "error"
            let rank: Int
            if !active { rank = 4 }
            else if stat?.frozen == true { rank = 1 }
            else if degraded { rank = 2 }
            else if stat?.status == "healthy" { rank = 0 }
            else { rank = 3 }
            return (p, activeIdx, active, stat, rank)
        }
        let activeOnly = enriched.filter(\.isActive)
        let displayed = (activeOnly.isEmpty ? enriched : activeOnly).sorted { a, b in
            if a.rank != b.rank { return a.rank < b.rank }
            if a.isActive && b.isActive && a.activeIdx != b.activeIdx { return a.activeIdx < b.activeIdx }
            return a.p.name < b.p.name
        }.prefix(5)

        return LapwingCard(padding: 16, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 7) {
                    Image(systemName: "cloud")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.sky, scheme))
                    Text(model.t("overview.routing_status", fallback: "Upstream routes"))
                        .font(.system(size: 13.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                        .lineLimit(1)
                        .fixedSize()
                    Text(
                        model.t("overview.enabled_count", fallback: "{{count}} of {{total}} enabled")
                            .replacingOccurrences(of: "{{count}}", with: "\(activeProvidersCount)")
                            .replacingOccurrences(of: "{{total}}", with: "\(totalProvidersCount)")
                    )
                        .font(.system(size: 10.5, weight: .medium))
                        .lineLimit(1)
                        .fixedSize()
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.slate100(scheme)))
                        .lineLimit(1)
                        .fixedSize()
                    Spacer(minLength: 4)
                    if !providers.isEmpty {
                        Button("\(model.t("overview.manage_routes", fallback: "Manage channels")) >") {
                            model.selectedTab = .providers
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                        .fixedSize()
                    }
                    Button {
                        model.pendingAddProvider = true
                        model.selectedTab = .providers
                    } label: {
                        Text("+ \(model.t("overview.add_upstream", fallback: "Add Upstream"))")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                    }
                    .buttonStyle(.plain)
                    .fixedSize()
                }

                if providers.isEmpty {
                    Text(model.t("overview.no_active_routes", fallback: "No upstream providers configured yet."))
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .frame(maxWidth: .infinity, alignment: .center)
                        .padding(.vertical, 26)
                } else {
                    VStack(spacing: 0) {
                        ForEach(Array(displayed.enumerated()), id: \.element.p.name) { idx, item in
                            if idx > 0 { Divider().background(LapwingTheme.borderSubtle(scheme)) }
                            upstreamRouteRow(item.p, activeIdx: item.activeIdx, isActive: item.isActive, stat: item.stat)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
    }

    private func upstreamRouteRow(_ p: ProviderRecord, activeIdx: Int, isActive: Bool, stat: ProviderHealthSummary?) -> some View {
        let priorityLabel = isActive && activeIdx >= 0 ? "P\(activeIdx + 1)" : "OFF"
        let isDegraded = stat?.status == "degraded" || stat?.status == "offline" || stat?.status == "error"
        let errOpen = expandedProviderError == p.name
        let displayLabel = (p.label?.isEmpty == false)
            ? "\(p.name) · \(p.label!)"
            : "\(p.name) (\(LapwingTheme.protocolDisplayName(p.type)))"
        let frozenEntry = model.frozenProviders.first { $0.provider == p.name }
        let isFrozen = stat?.frozen == true || frozenEntry != nil
        let remainingMS = stat?.frozenRemainingMS ?? frozenEntry?.remainingMS ?? 0

        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 9) {
                ProviderGlyph(name: p.label ?? p.name, type: p.type, size: 20)
                Text(displayLabel)
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                    .lineLimit(1)
                Spacer(minLength: 6)

                if !isActive {
                    HStack(spacing: 4) {
                        Circle().fill(LapwingTheme.text400(scheme)).frame(width: 5.5, height: 5.5)
                        Text(model.t("common.offline", fallback: "OFFLINE"))
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                } else if isFrozen {
                    HStack(spacing: 6) {
                        Image(systemName: "snowflake")
                            .font(.system(size: 10.5))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        Text(
                            model.t("frozen.badge_paused_short", fallback: "Paused · {{remaining}}")
                                .replacingOccurrences(of: "{{remaining}}", with: LapwingTheme.formatDuration(max(1000, remainingMS)))
                        )
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        Button(unfreezingProvider == p.name ? "…" : model.t("frozen.btn_unfreeze_short", fallback: "Unfreeze")) {
                            unfreezingProvider = p.name
                            Task {
                                await model.unfreeze(p.name)
                                unfreezingProvider = nil
                            }
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.amber600))
                        .disabled(unfreezingProvider == p.name)
                    }
                } else if isDegraded {
                    HStack(spacing: 5) {
                        Circle().fill(LapwingTheme.rose).frame(width: 5.5, height: 5.5)
                        Text(model.t("overview.status_warning", fallback: "Warning"))
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                        if let err = stat?.lastError, !err.isEmpty {
                            Button(errOpen ? model.t("frozen.btn_collapse", fallback: "Hide error") : model.t("overview.failure_reason", fallback: "View error")) {
                                expandedProviderError = errOpen ? nil : p.name
                            }
                            .buttonStyle(.plain)
                            .font(.system(size: 10, weight: .medium))
                            .underline()
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                        }
                    }
                } else if stat?.status == "healthy" {
                    HStack(spacing: 4) {
                        Circle().fill(LapwingTheme.emerald).frame(width: 5.5, height: 5.5)
                        Text(model.t("overview.status_normal", fallback: "Normal"))
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                    }
                } else {
                    Text(model.t("providers.status_untested", fallback: "Untested"))
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }

                // Priority badge
                let pColor: Color = priorityLabel == "OFF" ? LapwingTheme.text400(scheme) : (priorityLabel == "P1" ? LapwingTheme.amber : LapwingTheme.violet500)
                Text(priorityLabel)
                    .font(.system(size: 10, weight: .semibold, design: .monospaced))
                    .foregroundStyle(priorityLabel == "OFF" ? LapwingTheme.text400(scheme) : LapwingTheme.labelColor(pColor, scheme))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(RoundedRectangle(cornerRadius: 5).fill(priorityLabel == "OFF" ? LapwingTheme.slate100(scheme) : LapwingTheme.tint50(pColor, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(priorityLabel == "OFF" ? LapwingTheme.border(scheme) : LapwingTheme.tint200(pColor, scheme), lineWidth: 0.75))

                Button {
                    model.pendingProviderName = p.name
                    model.selectedTab = .providers
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.system(size: 12, weight: .bold))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .frame(width: 24, height: 24)
                }
                .buttonStyle(.plain)
                .help(model.t("overview.tip_view_provider", fallback: "Open provider details"))
            }

            if isActive && isDegraded && errOpen, let err = stat?.lastError, !err.isEmpty {
                Text(err)
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                    .textSelection(.enabled)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 0.75))
            }
        }
        .padding(.vertical, 8)
    }

    private var recentRequestsCard: some View {
        LapwingCard(padding: 16, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 7) {
                    Image(systemName: "list.number")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    Text(model.t("overview.recent_requests", fallback: "Recent Requests"))
                        .font(.system(size: 13.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Spacer()
                    Button("\(model.t("overview.view_all", fallback: "View All")) >") {
                        model.selectedTab = .logs
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                }

                // Table header + rows (resizable, horizontally scrollable, right-click column menu)
                let cols = recentColumns
                let spacing: CGFloat = 8
                let contentWidth = recentColumnStore.totalWidth(for: cols, spacing: spacing, horizontalPadding: 0)
                let timeSpec = rCol("time", in: cols)
                let modelSpec = rCol("model", in: cols)
                let upstreamSpec = rCol("upstream", in: cols)
                let statusSpec = rCol("status", in: cols)
                let latencySpec = rCol("latency", in: cols)
                let visibleRows = Array(model.recentLogs.prefix(6))

                GeometryReader { geo in
                    let tableWidth = max(geo.size.width, contentWidth)
                    let extra = max(0, tableWidth - contentWidth)
                    ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                        VStack(alignment: .leading, spacing: 0) {
                            HStack(spacing: spacing) {
                                if recentColumnStore.isVisible(timeSpec) {
                                    ResizableColumnHeaderCell(store: recentColumnStore, spec: timeSpec, alignment: .leading) {
                                        Text(timeSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                    }
                                }
                                ResizableColumnHeaderCell(store: recentColumnStore, spec: modelSpec, alignment: .leading, extraWidth: extra) {
                                    Text(modelSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                                if recentColumnStore.isVisible(upstreamSpec) {
                                    ResizableColumnHeaderCell(store: recentColumnStore, spec: upstreamSpec, alignment: .leading) {
                                        Text(upstreamSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                    }
                                }
                                if recentColumnStore.isVisible(statusSpec) {
                                    ResizableColumnHeaderCell(store: recentColumnStore, spec: statusSpec, alignment: .center) {
                                        Text(statusSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .center)
                                    }
                                }
                                if recentColumnStore.isVisible(latencySpec) {
                                    ResizableColumnHeaderCell(store: recentColumnStore, spec: latencySpec, alignment: .trailing) {
                                        Text(latencySpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                                    }
                                }
                            }
                            .font(.system(size: 10.5, weight: .medium))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                            .padding(.bottom, 4)
                            .columnVisibilityMenu(store: recentColumnStore, columns: cols)

                            Divider().background(LapwingTheme.borderSubtle(scheme))

                            if visibleRows.isEmpty {
                                Text(model.t("overview.no_requests", fallback: "No requests recorded yet."))
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.text400(scheme))
                                    .frame(maxWidth: .infinity, alignment: .center)
                                    .padding(.vertical, 22)
                            } else {
                                ScrollView(.vertical) {
                                    LazyVStack(spacing: 0) {
                                        ForEach(Array(recentRowStreamer.slice(visibleRows).enumerated()), id: \.element.id) { idx, log in
                                            if idx > 0 { Divider().background(LapwingTheme.borderSubtle(scheme).opacity(0.6)) }
                                            recentRequestRow(log, cols: cols, extraModelWidth: extra)
                                        }
                                    }
                                }
                                .streamRows(recentRowStreamer, count: visibleRows.count, signature: "overview-recent")
                            }
                        }
                        .frame(width: tableWidth, alignment: .leading)
                    }
                }
                .frame(height: visibleRows.isEmpty ? 96 : CGFloat(visibleRows.count) * 40 + 36)
                .clipped()
            }
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
    }

    private func recentRequestRow(_ log: RequestMetric, cols: [TableColumnSpec], extraModelWidth: CGFloat) -> some View {
        let isSuccess = log.success ?? true
        let statusCode = log.statusCode ?? (isSuccess ? 200 : 500)
        let errText = (log.errorMsg ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let errOpen = expandedLogError == log.id
        let timeSpec = rCol("time", in: cols)
        let modelSpec = rCol("model", in: cols)
        let upstreamSpec = rCol("upstream", in: cols)
        let statusSpec = rCol("status", in: cols)
        let latencySpec = rCol("latency", in: cols)

        return VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 8) {
                if recentColumnStore.isVisible(timeSpec) {
                    Text(LapwingTheme.shortTime(log.timestamp))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .lineLimit(1)
                        .frame(width: recentColumnStore.width(for: timeSpec), alignment: .leading)
                        .clipped()
                }

                Text(log.requestedModel ?? log.model ?? "—")
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                    .lineLimit(1)
                    .frame(width: recentColumnStore.width(for: modelSpec) + extraModelWidth, alignment: .leading)
                    .clipped()

                if recentColumnStore.isVisible(upstreamSpec) {
                    Text(log.provider ?? "—")
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .lineLimit(1)
                        .frame(width: recentColumnStore.width(for: upstreamSpec), alignment: .leading)
                        .clipped()
                }

                if recentColumnStore.isVisible(statusSpec) {
                    Group {
                        if !isSuccess && !errText.isEmpty {
                            Button {
                                expandedLogError = errOpen ? nil : log.id
                            } label: {
                                StatusPill(text: "\(statusCode)", color: LapwingTheme.rose, dot: true)
                            }
                            .buttonStyle(.plain)
                            .help(model.t("providers.tip_toggle_error_detail", fallback: "Click to toggle error details"))
                        } else {
                            StatusPill(
                                text: "\(statusCode)",
                                color: isSuccess ? LapwingTheme.emerald : LapwingTheme.rose,
                                dot: true
                            )
                        }
                    }
                    .frame(width: recentColumnStore.width(for: statusSpec), alignment: .center)
                    .clipped()
                }

                if recentColumnStore.isVisible(latencySpec) {
                    Text(LapwingTheme.formatLatency(log.durationMS))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .lineLimit(1)
                        .frame(width: recentColumnStore.width(for: latencySpec), alignment: .trailing)
                        .clipped()
                }
            }

            if !isSuccess && errOpen && !errText.isEmpty {
                Text(errText)
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                    .textSelection(.enabled)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 0.75))
            }
        }
        .padding(.vertical, 7)
    }

    // MARK: - Helpers

    private func performToggleAgent(id: String, nextActive: Bool) async {
        togglingAgents.insert(id)
        defer { togglingAgents.remove(id) }
        do {
            if nextActive {
                _ = try await model.admin.applyAgent(agentID: id)
                model.statusMessage = "Connected \(id) to OpenLapwing"
            } else {
                _ = try await model.admin.restoreAgent(agentID: id)
                model.statusMessage = "Restored \(id) configuration"
            }
            await model.fetchAgents(reportError: false)
            await model.fetchStats()
        } catch {
            model.errorMessage = error.localizedDescription
        }
    }

    private func verifyActiveProviders(_ activeList: [ProviderRecord]) async {
        quickVerifying = true
        defer { quickVerifying = false }
        var okCount = 0
        for p in activeList.prefix(3) {
            if let res = try? await model.admin.testProvider(p.name),
               res.status == "healthy", (res.error ?? "").isEmpty {
                okCount += 1
            }
        }
        await model.fetchConfig()
        await model.fetchStats()
        await model.fetchRoutes()
        if okCount > 0 {
            model.statusMessage = "Verified \(okCount) provider(s) successfully"
        } else {
            model.errorMessage = "No active providers passed verification"
        }
    }

    private func formatNumber(_ value: Int) -> String {
        let nf = NumberFormatter()
        nf.numberStyle = .decimal
        return nf.string(from: NSNumber(value: value)) ?? "\(value)"
    }
}
