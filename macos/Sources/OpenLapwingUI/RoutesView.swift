import LapwingClient
import SwiftUI

struct RoutesView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private enum ModalityTab: String, CaseIterable, Identifiable {
        case chat, image, audio, video
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .chat: return "routes.tab_text"
            case .image: return "routes.tab_image"
            case .audio: return "routes.tab_audio"
            case .video: return "routes.tab_video"
            }
        }
        var title: String {
            switch self {
            case .chat: return "Text"
            case .image: return "Image"
            case .audio: return "Audio"
            case .video: return "Video"
            }
        }
    }

    private enum AudioScope: String, CaseIterable, Identifiable {
        case audio_tts, audio_stt, music
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .audio_tts: return "multimodal.sub_tts"
            case .audio_stt: return "multimodal.sub_stt"
            case .music: return "multimodal.sub_music"
            }
        }
        var title: String {
            switch self {
            case .audio_tts: return "TTS Speech"
            case .audio_stt: return "STT Transcribe"
            case .music: return "Music Gen"
            }
        }
    }

    private enum DraftMode: String, CaseIterable, Identifiable {
        case scene, redirect
        var id: String { rawValue }
    }

    private struct DraftException: Identifiable, Equatable {
        let uid: UUID = UUID()
        var id: UUID { uid }
        var provider: String = ""
        var model: String = ""
    }

    private struct DraftTarget: Identifiable, Equatable {
        let uid: UUID = UUID()
        var id: UUID { uid }
        var kind: TargetKind = .provider
        var provider: String = ""       // "" = Any active provider
        var freeMode: String = ""       // "" | "model" | "provider"
        var model: String = ""
        var route: String = ""
        var enabled: Bool = true
        var exceptions: [DraftException] = []
    }

    private enum TargetKind: String {
        case provider, route
    }

    private static let freeModeModelValue = "__free_mode_model__"
    private static let freeModeProviderValue = "__free_mode_provider__"

    // View state
    @State private var searchText = ""
    @State private var activeTab: ModalityTab = .chat
    @State private var audioScope: AudioScope = .audio_tts
    @State private var expandedChains: Set<String> = []
    @State private var policyExpanded = false
    @State private var defaultModelPickerOpen = false
    @State private var refreshing = false
    @State private var copiedID: String? = nil

    // Drawer editor state
    @State private var drawerOpen = false
    @State private var editingOriginalID: String? = nil
    @State private var editingBuiltin = false
    @State private var draftMode: DraftMode = .scene
    @State private var draftID = ""
    @State private var draftDescription = ""
    @State private var draftStrategy = "priority"
    @State private var draftEnabled = true
    @State private var draftMinContext = ""
    @State private var draftTargets: [DraftTarget] = []
    @State private var drawerError: String? = nil
    @State private var drawerSaving = false

    // Delete confirm dialog state
    @State private var deletingRouteID: String? = nil
    @State private var deletingBusy = false

    // MARK: - Derived Data

    private var providers: [ProviderRecord] {
        model.config?.config.providers ?? []
    }

    private var activeProviderSet: Set<String> {
        guard let cfg = model.config?.config else { return [] }
        if let active = cfg.activeProviders {
            return Set(active.map { $0.lowercased() })
        }
        return Set(providers.map { $0.name.lowercased() })
    }

    private var activeProviders: [ProviderRecord] {
        providers.filter { activeProviderSet.contains($0.name.lowercased()) }
    }

    private var inactiveProviders: [ProviderRecord] {
        providers.filter { !activeProviderSet.contains($0.name.lowercased()) }
    }

    private var realModelLowerSet: Set<String> {
        var set: Set<String> = []
        for p in activeProviders {
            for m in p.models ?? [] {
                let t = m.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !t.isEmpty else { continue }
                if let st = p.modelStatus?[t], (!st.available || st.disabled == true) { continue }
                set.insert(t.lowercased())
            }
        }
        return set
    }

    private func displayName(for name: String?) -> String {
        let trimmed = (name ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        if let rec = providers.first(where: { $0.name.lowercased() == trimmed.lowercased() }) {
            let lbl = (rec.label ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !lbl.isEmpty && !trimmed.lowercased().contains(lbl.lowercased()) {
                return "\(trimmed) · \(lbl)"
            }
        }
        return trimmed
    }

    private func routeModality(_ route: RouteStatus) -> ModalityTab {
        let raw = (route.modality ?? "").lowercased()
        if raw == "image" { return .image }
        if raw == "video" { return .video }
        if raw == "audio_tts" || raw == "audio_stt" || raw == "music" || raw == "audio" { return .audio }
        let idLower = route.id.lowercased()
        if idLower.contains("image") || idLower.contains("dall-e") || idLower.contains("flux") || idLower.contains("poster") { return .image }
        if idLower.contains("video") || idLower.contains("sora") || idLower.contains("veo") { return .video }
        if idLower.contains("tts") || idLower.contains("stt") || idLower.contains("voice") || idLower.contains("music") || idLower.contains("audio") { return .audio }
        return .chat
    }

    private var builtinAutoRoute: RouteStatus? {
        model.routes.first(where: { $0.builtin == true || $0.id == "auto" })
    }

    private var customRoutes: [RouteStatus] {
        model.routes.filter { !($0.builtin == true || $0.id == "auto") }
    }

    private func customCount(for tab: ModalityTab) -> Int {
        customRoutes.filter { routeModality($0) == tab }.count
    }

    private func poolReady(for tab: ModalityTab) -> Bool {
        switch tab {
        case .chat: return (builtinAutoRoute?.poolModels ?? builtinAutoRoute?.availableTargets ?? 0) > 0
        case .image: return (model.mediaPools?.image?.availableModels ?? 0) > 0
        case .audio:
            return (model.mediaPools?.audioTTS?.availableModels ?? 0)
                + (model.mediaPools?.audioSTT?.availableModels ?? 0)
                + (model.mediaPools?.music?.availableModels ?? 0) > 0
        case .video: return (model.mediaPools?.video?.availableModels ?? 0) > 0
        }
    }

    private var filteredCustomRoutes: [RouteStatus] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return customRoutes.filter { r in
            if routeModality(r) != activeTab { return false }
            guard !q.isEmpty else { return true }
            if r.id.lowercased().contains(q) { return true }
            if (r.description ?? "").lowercased().contains(q) { return true }
            return (r.targets ?? []).contains { t in
                (t.provider ?? "").lowercased().contains(q)
                    || (t.model ?? "").lowercased().contains(q)
                    || (t.route ?? "").lowercased().contains(q)
            }
        }
    }

    private var activeMediaPool: MediaPool? {
        switch activeTab {
        case .chat: return nil
        case .image: return model.mediaPools?.image
        case .video: return model.mediaPools?.video
        case .audio:
            switch audioScope {
            case .audio_tts: return model.mediaPools?.audioTTS
            case .audio_stt: return model.mediaPools?.audioSTT
            case .music: return model.mediaPools?.music
            }
        }
    }

    private var mediaCandidatesForActivePool: [(provider: String, model: String)] {
        let wantedMod: String = {
            switch activeTab {
            case .image: return "image"
            case .video: return "video"
            case .audio: return audioScope.rawValue
            case .chat: return "chat"
            }
        }()
        return model.models
            .filter { m in
                let mm = (m.modality ?? "").lowercased()
                return mm == wantedMod && m.available != false && m.isAuto != true
            }
            .map { (provider: $0.providers?.first ?? "*", model: $0.id) }
    }

    private var defaultModel: String {
        let dm = (model.config?.config.defaultModel ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return dm.isEmpty ? "auto" : dm
    }

    private var draftOverridesModel: Bool {
        let trimmed = draftID.trimmingCharacters(in: .whitespacesAndNewlines)
        return !editingBuiltin && !trimmed.isEmpty && realModelLowerSet.contains(trimmed.lowercased())
    }

    private var existingRouteIDsForPicker: [String] {
        let current = (editingOriginalID ?? draftID).trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return model.routes
            .map(\.id)
            .filter { $0.lowercased() != current && $0.lowercased() != "auto" }
            .sorted()
    }

    // MARK: - Body

    var body: some View {
        ZStack {
            VStack(alignment: .leading, spacing: 14) {
                headerBar
                FrozenProvidersBannerView(onAddProvider: {
                    model.pendingAddProvider = true
                    model.selectedTab = .providers
                })
                toolbarRow
                infoBanner

                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        if activeTab == .chat, let auto = builtinAutoRoute, matchesSearch(auto) {
                            autoPoolCard(auto)
                        } else if activeTab != .chat && searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            mediaAutoPoolCard
                        }

                        ForEach(filteredCustomRoutes) { route in
                            customRouteCard(route)
                        }

                        if filteredCustomRoutes.isEmpty && searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            emptyStarterCards
                        }

                        if activeTab == .chat {
                            globalPolicyCard
                        }
                    }
                    .padding(.bottom, 20)
                }
            }
            .padding(24)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            if drawerOpen {
                routeEditorDrawer
                    .zIndex(20)
            }

            if defaultModelPickerOpen {
                ModelPickerModalView(
                    title: model.t("models.select_default_model", fallback: "Select Default Model"),
                    subtitle: model.t("models.default_model_modal_desc", fallback: "Choose the default model routed when clients request auto or omit a model."),
                    currentModel: defaultModel,
                    allowAuto: true,
                    allowCustomModel: true,
                    onSelect: { selectedID, _ in
                        Task { await model.setDefaultModel(selectedID) }
                    },
                    onClose: { defaultModelPickerOpen = false }
                )
                .zIndex(30)
            }

            if let targetID = deletingRouteID {
                CenteredModal(width: 440, onClose: { if !deletingBusy { deletingRouteID = nil } }) {
                    ConfirmDialogView(
                        title: model.t("routes.confirm_delete_title", fallback: "Delete Route"),
                        subtitle: targetID,
                        description: model.t(
                            "routes.confirm_delete_desc",
                            fallback: "Are you sure you want to delete custom route '{{id}}'? Clients requesting this model ID will stop matching it immediately."
                        ).replacingOccurrences(of: "{{id}}", with: targetID),
                        icon: "trash.fill",
                        confirmLabel: model.t("routes.confirm_delete_title", fallback: "Delete Route"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .danger,
                        loading: deletingBusy,
                        onConfirm: { Task { await confirmDelete(targetID) } },
                        onCancel: { if !deletingBusy { deletingRouteID = nil } }
                    )
                }
                .zIndex(40)
            }
        }
        .animation(.easeOut(duration: 0.2), value: drawerOpen)
    }

    // MARK: - Header & Toolbar

    private var headerBar: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text(model.t("routes.title", fallback: "Routes"))
                    .font(.system(size: 24, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("routes.subtitle", fallback: "Configure the built-in auto route and custom virtual route IDs with ordered failover chains or round-robin balancing."))
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            Spacer()
            HStack(spacing: 8) {
                Button {
                    Task {
                        refreshing = true
                        await model.fetchRoutes()
                        await model.fetchConfig()
                        refreshing = false
                    }
                } label: {
                    Label(model.t("common.refresh", fallback: "Refresh"), systemImage: "arrow.clockwise")
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                .disabled(refreshing)

                Button {
                    openCreateDrawer(mode: .scene)
                } label: {
                    Label(model.t("routes.btn_new", fallback: "New Route"), systemImage: "plus")
                }
                .buttonStyle(PrimaryVioletButtonStyle())
            }
        }
    }

    private var toolbarRow: some View {
        HStack(spacing: 12) {
            HStack(spacing: 8) {
                Text(model.t("routes.list_section_title", fallback: "Routes"))
                    .font(.system(size: 13.5, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text("\(1 + customCount(for: activeTab))")
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text700(scheme))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2.5)
                    .background(Capsule().fill(LapwingTheme.slate100(scheme)))
            }

            // 4-tab modality segmented control
            HStack(spacing: 2) {
                ForEach(ModalityTab.allCases) { tab in
                    let active = activeTab == tab
                    let cnt = customCount(for: tab)
                    let ready = poolReady(for: tab)
                    Button {
                        activeTab = tab
                    } label: {
                        HStack(spacing: 5) {
                            Text(model.t(tab.localizedKey, fallback: tab.title))
                                .font(.system(size: 12, weight: active ? .semibold : .medium))
                            if cnt > 0 {
                                Text("\(cnt)")
                                    .font(.system(size: 10, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(active ? LapwingTheme.text700(scheme) : LapwingTheme.mutedText(scheme))
                            } else if ready {
                                Circle()
                                    .fill(LapwingTheme.emerald.opacity(0.85))
                                    .frame(width: 6, height: 6)
                            }
                        }
                        .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(active ? LapwingTheme.panel(scheme) : Color.clear)
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(active ? LapwingTheme.border(scheme) : Color.clear, lineWidth: 0.75)
                        )
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(3)
            .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.surface(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))

            Spacer()

            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                TextField(model.t("routes.search_placeholder", fallback: "Search route ID, target model, or provider"), text: $searchText)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                if !searchText.isEmpty {
                    Button { searchText = "" } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .frame(width: 260)
            .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
    }

    private var infoBanner: some View {
        HStack(spacing: 8) {
            Image(systemName: "info.circle")
                .font(.system(size: 12.5))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
            Text(
                activeTab == .chat
                    ? model.t("routes.v1_models_hint", fallback: "Enabled routes take effect immediately and sync to connected agents. Reopen running Codex, OpenCode, or Pi sessions to refresh their /models menu.")
                    : model.t("routes.media_tab_hint", fallback: "Built-in multimodal auto pools automatically route across active providers supporting this media endpoint. Add custom routes to pin or redirect model IDs.")
            )
            .font(.system(size: 11.5))
            .foregroundStyle(LapwingTheme.mutedText(scheme))
            Spacer()
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(RoundedRectangle(cornerRadius: 11, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.9)))
        .overlay(RoundedRectangle(cornerRadius: 11, style: .continuous).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 1))
    }

    // MARK: - Built-in `auto` Pool Card

    private func autoPoolCard(_ route: RouteStatus) -> some View {
        let targets = route.targets ?? []
        let expandKey = "auto"
        let isExpanded = expandedChains.contains(expandKey)
        let visible = isExpanded ? targets : Array(targets.prefix(8))
        let hidden = max(0, targets.count - visible.count)
        let poolCount = route.poolModels ?? route.availableTargets ?? 0
        let totalPool = route.totalTargets ?? max(poolCount, route.poolModels ?? 0)
        let poolProviders = route.poolProviders ?? activeProviders.count
        let stratLabel = strategyDisplay(route.strategy ?? "auto_pool")

        return LapwingCard(
            padding: 16,
            cornerRadius: 16,
            borderColor: LapwingTheme.tint200(LapwingTheme.violet500, scheme)
        ) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    // auto pill badge
                    HStack(spacing: 5) {
                        Image(systemName: "sparkles").font(.system(size: 11.5))
                        Text("auto").font(.system(size: 12.5, weight: .bold, design: .monospaced))
                    }
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))

                    copyButton("auto")

                    StatusPill(text: model.t("routes.badge_default", fallback: "Default"), color: LapwingTheme.violet500)

                    pillWithIcon(stratLabel, icon: "sparkles")

                    StatusPill(
                        text: model.t("routes.status_pool_ranked", fallback: "{{avail}}/{{total}} in auto pool")
                            .replacingOccurrences(of: "{{avail}}", with: "\(poolCount)")
                            .replacingOccurrences(of: "{{total}}", with: "\(max(totalPool, poolCount))"),
                        color: poolCount > 0 ? LapwingTheme.emerald : LapwingTheme.amber,
                        dot: true
                    )

                    if let minCtx = route.minContext, minCtx > 0 {
                        pillWithIcon(
                            model.t("routes.badge_min_context", fallback: "Min {{context}}")
                                .replacingOccurrences(of: "{{context}}", with: LapwingTheme.formatContext(minCtx)),
                            icon: "arrow.up.to.line"
                        )
                        .help(model.t("routes.tip_min_context", fallback: "Models below this context window (or with unknown context) are ignored."))
                    }

                    if let ctx = route.contextLength, ctx > 0 {
                        pillWithIcon(
                            model.t("routes.badge_context", fallback: "{{context}} context")
                                .replacingOccurrences(of: "{{context}}", with: LapwingTheme.formatContext(ctx)),
                            icon: "cpu"
                        )
                        .help(model.t("routes.tip_context_window", fallback: "Lowest context window across this route's targets (targets with unknown context are ignored)."))
                    }

                    Spacer()

                    Button {
                        model.pendingPlaygroundModel = "auto"
                        model.pendingPlaygroundMode = "chat"
                        model.selectedTab = .playground
                    } label: {
                        Label(model.t("routes.btn_test", fallback: "Test"), systemImage: "play")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button {
                        openBuiltinAutoDrawer(route)
                    } label: {
                        Label(model.t("routes.btn_configure", fallback: "Configure"), systemImage: "slider.horizontal.3")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.violet500))
                }

                Text(model.t("routes.auto_pool_desc", fallback: "Dynamically routes across verified available models in active providers by session affinity, quota headroom, and health."))
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))

                HStack(spacing: 6) {
                    Text(
                        model.t("routes.auto_live_list_label", fallback: "Current auto pool ({{providers}} active providers · {{models}} verified models; untested models are excluded):")
                            .replacingOccurrences(of: "{{providers}}", with: "\(poolProviders)")
                            .replacingOccurrences(of: "{{models}}", with: "\(poolCount)")
                    )
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    Button {
                        model.selectedTab = .providers
                    } label: {
                        HStack(spacing: 2) {
                            Text(model.t("routes.btn_test_models_in_providers", fallback: "Test models in Providers"))
                            Image(systemName: "chevron.right").font(.system(size: 9, weight: .bold))
                        }
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    }
                    .buttonStyle(.plain)
                }

                if !visible.isEmpty {
                    targetChipFlow(targets: visible, hiddenCount: hidden, isExpanded: isExpanded, expandKey: expandKey)
                }
            }
        }
    }

    private var mediaAutoPoolCard: some View {
        let pool = activeMediaPool
        let avail = pool?.availableModels ?? 0
        let endpoint = pool?.endpoint ?? defaultEndpoint(for: activeTab, audio: audioScope)
        let candidates = mediaCandidatesForActivePool
        let expandKey = "__media_\(activeTab.rawValue)_\(audioScope.rawValue)"
        let isExpanded = expandedChains.contains(expandKey)
        let visible = isExpanded ? candidates : Array(candidates.prefix(8))
        let hidden = max(0, candidates.count - visible.count)

        return LapwingCard(padding: 16, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    HStack(spacing: 5) {
                        Image(systemName: "sparkles").font(.system(size: 11.5))
                        Text("auto").font(.system(size: 12.5, weight: .bold, design: .monospaced))
                    }
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))

                    StatusPill(text: model.t("routes.badge_builtin_pool", fallback: "Built-in Pool"), color: LapwingTheme.mutedText(scheme))
                    StatusPill(
                        text: avail > 0
                            ? model.t("routes.media_pool_avail", fallback: "{{count}} available").replacingOccurrences(of: "{{count}}", with: "\(avail)")
                            : model.t("routes.status_unavailable", fallback: "Unavailable"),
                        color: avail > 0 ? LapwingTheme.emerald : LapwingTheme.amber,
                        dot: true
                    )
                    Text("POST \(endpoint)")
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))

                    Spacer()

                    Button {
                        model.copyToClipboard(buildRouteCurl(routeID: "auto", tab: activeTab))
                    } label: {
                        Label(model.t("models.copy_curl", fallback: "Copy cURL"), systemImage: "terminal")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button {
                        model.pendingPlaygroundModel = "auto"
                        model.pendingPlaygroundMode = activeTab.rawValue
                        model.selectedTab = .playground
                    } label: {
                        Label(model.t("routes.btn_test", fallback: "Test"), systemImage: "play")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                }

                // Audio Scope Bar
                if activeTab == .audio {
                    HStack(spacing: 4) {
                        ForEach(AudioScope.allCases) { sc in
                            let on = audioScope == sc
                            Button {
                                audioScope = sc
                            } label: {
                                Text(model.t(sc.localizedKey, fallback: sc.title))
                                    .font(.system(size: 11, weight: on ? .semibold : .medium))
                                    .foregroundStyle(on ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.mutedText(scheme))
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 4)
                                    .background(RoundedRectangle(cornerRadius: 7).fill(on ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : Color.clear))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(2.5)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))
                }

                if !visible.isEmpty {
                    LapwingFlowLayout(spacing: 6) {
                        ForEach(Array(visible.enumerated()), id: \.offset) { idx, c in
                            HStack(spacing: 5) {
                                Text("#\(idx + 1)")
                                    .font(.system(size: 10, weight: .bold, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                Circle().fill(LapwingTheme.emerald).frame(width: 5.5, height: 5.5)
                                Text("\(displayName(for: c.provider)) / \(c.model)")
                                    .font(.system(size: 11, design: .monospaced))
                                    .lineLimit(1)
                            }
                            .padding(.horizontal, 9)
                            .padding(.vertical, 5)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                        }
                        if hidden > 0 {
                            expandChip(model.t("routes.btn_show_more", fallback: "+{{count}} more").replacingOccurrences(of: "{{count}}", with: "\(hidden)")) { expandedChains.insert(expandKey) }
                        } else if isExpanded && candidates.count > 8 {
                            expandChip(model.t("routes.btn_show_less", fallback: "Show less")) { expandedChains.remove(expandKey) }
                        }
                    }
                } else {
                    Text(model.t("routes.media_pool_empty", fallback: "No active providers currently expose verified models for this endpoint."))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
            }
        }
    }

    // MARK: - Custom Route Card

    private func customRouteCard(_ route: RouteStatus) -> some View {
        let targets = route.targets ?? []
        let expandKey = route.id
        let isExpanded = expandedChains.contains(expandKey)
        let visible = isExpanded ? targets : Array(targets.prefix(8))
        let hidden = max(0, targets.count - visible.count)
        let tab = routeModality(route)
        let avail = route.available == true
        let frozen = route.allFrozen == true

        return LapwingCard(
            padding: 16,
            cornerRadius: 16,
            borderColor: frozen ? LapwingTheme.tint200(LapwingTheme.amber, scheme) : LapwingTheme.border(scheme)
        ) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text(route.id)
                        .font(.system(size: 13.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 4)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))

                    copyButton(route.id)

                    pillWithIcon(strategyDisplay(route.strategy ?? "priority"), icon: route.strategy == "round_robin" ? "shuffle" : "arrow.triangle.branch")

                    if tab != .chat {
                        StatusPill(text: model.t(tab.localizedKey, fallback: tab.title), color: LapwingTheme.sky)
                    }

                    if route.overridesModel == true || realModelLowerSet.contains(route.id.lowercased()) {
                        StatusPill(text: model.t("routes.badge_overrides", fallback: "Overrides model"), color: LapwingTheme.amber)
                            .help(model.t("routes.tip_overrides_model", fallback: "Matches an existing model ID; requests for this ID will use this route first."))
                    }

                    if frozen {
                        let remText = LapwingTheme.formatDuration(route.frozenRemainingMS ?? 0)
                        HStack(spacing: 4) {
                            Image(systemName: "snowflake")
                                .font(.system(size: 10, weight: .semibold))
                            Text(
                                model.t("routes.status_all_frozen", fallback: "Paused ({{remaining}})")
                                    .replacingOccurrences(of: "{{remaining}}", with: remText)
                            )
                            .font(.system(size: 10.5, weight: .semibold))
                        }
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Capsule().fill(LapwingTheme.tint50(LapwingTheme.amber, scheme)))
                        .overlay(Capsule().strokeBorder(LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 0.75))
                        .help(targetReasonLabel("frozen", remainingMS: route.frozenRemainingMS))
                    } else if route.enabled == false {
                        StatusPill(
                            text: model.t("routes.status_disabled", fallback: "Disabled"),
                            color: LapwingTheme.mutedText(scheme),
                            dot: true
                        )
                    } else {
                        StatusPill(
                            text: model.t("routes.status_targets_avail", fallback: "{{avail}}/{{total}} available")
                                .replacingOccurrences(of: "{{avail}}", with: "\(route.availableTargets ?? 0)")
                                .replacingOccurrences(of: "{{total}}", with: "\(route.enabledTargets ?? route.totalTargets ?? 0)"),
                            color: avail ? LapwingTheme.emerald : LapwingTheme.amber,
                            dot: true
                        )
                    }

                    if let minCtx = route.minContext, minCtx > 0 {
                        pillWithIcon(
                            model.t("routes.badge_min_context", fallback: "Min {{context}}")
                                .replacingOccurrences(of: "{{context}}", with: LapwingTheme.formatContext(minCtx)),
                            icon: "arrow.up.to.line"
                        )
                        .help(model.t("routes.tip_min_context", fallback: "Models below this context window (or with unknown context) are ignored."))
                    }

                    if let ctx = route.contextLength, ctx > 0 {
                        pillWithIcon(
                            model.t("routes.badge_context", fallback: "{{context}} context")
                                .replacingOccurrences(of: "{{context}}", with: LapwingTheme.formatContext(ctx)),
                            icon: "cpu"
                        )
                        .help(model.t("routes.tip_context_window", fallback: "Lowest context window across this route's targets (targets with unknown context are ignored)."))
                    }

                    Spacer()

                    LapwingSwitch(
                        isOn: Binding(
                            get: { route.enabled ?? true },
                            set: { next in Task { await toggleRoute(route.id, enabled: next) } }
                        ),
                        activeColor: LapwingTheme.violet
                    )
                    .help(
                        (route.enabled ?? true)
                            ? model.t("routes.tip_disable_route", fallback: "Disable route")
                            : model.t("routes.tip_enable_route", fallback: "Enable route")
                    )

                    if tab != .chat {
                        Button {
                            model.copyToClipboard(buildRouteCurl(routeID: route.id, tab: tab))
                        } label: {
                            Image(systemName: "terminal")
                                .font(.system(size: 11.5))
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .help(model.t("models.copy_curl", fallback: "Copy cURL"))
                    }

                    Button {
                        model.pendingPlaygroundModel = route.id
                        model.pendingPlaygroundMode = tab.rawValue
                        model.selectedTab = .playground
                    } label: {
                        Label(model.t("routes.btn_test", fallback: "Test"), systemImage: "play")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button {
                        openEditDrawer(route)
                    } label: {
                        Image(systemName: "pencil")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .help(model.t("routes.btn_edit", fallback: "Edit route"))

                    Button {
                        deletingRouteID = route.id
                    } label: {
                        Image(systemName: "trash")
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .help(model.t("routes.confirm_delete_title", fallback: "Delete route"))
                }

                if let desc = route.description, !desc.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Text(desc)
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }

                if !visible.isEmpty {
                    targetChipFlow(targets: visible, hiddenCount: hidden, isExpanded: isExpanded, expandKey: expandKey)
                }
            }
        }
    }

    private func targetChipFlow(targets: [RouteTargetStatus], hiddenCount: Int, isExpanded: Bool, expandKey: String) -> some View {
        LapwingFlowLayout(spacing: 6) {
            ForEach(Array(targets.enumerated()), id: \.offset) { idx, t in
                let isDisabled = t.enabled == false
                let isFrozen = !isDisabled && (t.frozen == true)
                let isAvail = !isDisabled && !isFrozen && (t.available ?? false)
                let tip = targetTooltip(t)
                let borderColor: Color = isFrozen
                    ? LapwingTheme.tint200(LapwingTheme.amber, scheme)
                    : (isDisabled ? LapwingTheme.borderSubtle(scheme) : LapwingTheme.border(scheme))
                let bgColor: Color = isFrozen
                    ? LapwingTheme.tint50(LapwingTheme.amber, scheme)
                    : (isDisabled ? LapwingTheme.surface(scheme).opacity(0.5) : LapwingTheme.surface(scheme))

                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 5) {
                        Text("#\(idx + 1)")
                            .font(.system(size: 10.5, weight: .bold, design: .monospaced))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        if isFrozen {
                            Image(systemName: "snowflake")
                                .font(.system(size: 9.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        } else {
                            Circle()
                                .fill(isDisabled ? LapwingTheme.mutedText(scheme).opacity(0.45) : (isAvail ? LapwingTheme.emerald : LapwingTheme.rose))
                                .frame(width: 6, height: 6)
                        }
                        if let nested = t.route, !nested.isEmpty {
                            Text(model.t("routes.badge_route", fallback: "Route"))
                                .font(.system(size: 10, weight: .bold))
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                                .padding(.horizontal, 5.5)
                                .padding(.vertical, 1.5)
                                .background(RoundedRectangle(cornerRadius: 4).fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                            Text(nested)
                                .font(.system(size: 11, weight: .medium, design: .monospaced))
                                .strikethrough(isDisabled)
                                .foregroundStyle(isDisabled ? LapwingTheme.mutedText(scheme) : LapwingTheme.text900(scheme))
                        } else {
                            let pLabel: String = {
                                if let p = t.provider, !p.isEmpty { return displayName(for: p) }
                                if t.freeMode == "model" { return model.t("routes.really_free_short", fallback: "Really free") }
                                if t.freeMode == "provider" { return model.t("routes.any_free_short", fallback: "Free provider") }
                                return model.t("routes.any_provider_short", fallback: "Any provider")
                            }()
                            Text("\(pLabel) / \(t.model ?? "")")
                                .font(.system(size: 11, design: .monospaced))
                                .strikethrough(isDisabled)
                                .foregroundStyle(isDisabled ? LapwingTheme.mutedText(scheme) : LapwingTheme.text700(scheme))
                                .lineLimit(1)
                        }
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 5)
                    .background(RoundedRectangle(cornerRadius: 8).fill(bgColor))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(borderColor, lineWidth: 0.75))
                    .opacity(isDisabled ? 0.65 : 1)
                    .help(tip)

                    if let excs = t.exceptions, !excs.isEmpty {
                        ForEach(Array(excs.enumerated()), id: \.offset) { _, exc in
                            HStack(spacing: 4) {
                                Image(systemName: "arrow.turn.down.right")
                                    .font(.system(size: 9, weight: .bold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                Text(formatExceptionSummary(exc))
                                    .font(.system(size: 10, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                    .lineLimit(1)
                            }
                            .padding(.leading, 8)
                            .padding(.trailing, 7)
                            .padding(.vertical, 2)
                            .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 0.6))
                            .help("Exception: excludes \(formatExceptionSummary(exc)) from this target")
                        }
                    }
                }

                if idx < targets.count - 1 {
                    Image(systemName: "arrow.right")
                        .font(.system(size: 9.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.mutedText(scheme).opacity(0.75))
                }
            }
            if hiddenCount > 0 {
                expandChip(model.t("routes.btn_show_more", fallback: "+{{count}} more").replacingOccurrences(of: "{{count}}", with: "\(hiddenCount)")) { expandedChains.insert(expandKey) }
            } else if isExpanded && targets.count > 8 {
                expandChip(model.t("routes.btn_show_less", fallback: "Show less")) { expandedChains.remove(expandKey) }
            }
        }
    }

    private func targetReasonLabel(_ reason: String?, remainingMS: Int64?) -> String {
        switch (reason ?? "").lowercased() {
        case "disabled":
            return model.t("routes.reason_disabled", fallback: "Paused in route")
        case "provider_inactive":
            return model.t("routes.reason_provider_inactive", fallback: "Provider is currently inactive")
        case "model_disabled":
            return model.t("routes.reason_model_disabled", fallback: "Model is disabled on this provider")
        case "no_matching_provider":
            return model.t("routes.reason_no_match", fallback: "No active provider matches this target")
        case "excluded":
            return model.t("routes.reason_excluded", fallback: "Excluded by route exception")
        case "below_min_context":
            return model.t("routes.reason_below_min_context", fallback: "Below route minimum context")
        case "frozen":
            if let ms = remainingMS, ms > 0 {
                return model.t("routes.reason_frozen_remaining", fallback: "Paused due to rate limits ({{remaining}} left)")
                    .replacingOccurrences(of: "{{remaining}}", with: LapwingTheme.formatDuration(ms))
            }
            return model.t("routes.reason_frozen", fallback: "Paused due to repeated rate limits")
        case "cooldown":
            return model.t("routes.reason_cooldown", fallback: "Temporarily cooling down after an error")
        default:
            return reason ?? ""
        }
    }

    private func normalizeModelID(_ raw: String) -> String {
        var res = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if res.lowercased().hasPrefix("google/") {
            res = String(res.dropFirst("google/".count))
        }
        if res.lowercased().hasPrefix("models/") {
            res = String(res.dropFirst("models/".count))
        }
        return res
    }

    private func wildcardMatches(pattern: String, text: String) -> Bool {
        let p = Array(pattern.lowercased())
        let t = Array(text.lowercased())
        var pi = 0
        var ti = 0
        var starPI: Int? = nil
        var starTI = 0
        while ti < t.count {
            if pi < p.count && (p[pi] == "?" || p[pi] == t[ti]) {
                pi += 1
                ti += 1
            } else if pi < p.count && p[pi] == "*" {
                starPI = pi
                starTI = ti
                pi += 1
            } else if let sp = starPI {
                pi = sp + 1
                starTI += 1
                ti = starTI
            } else {
                return false
            }
        }
        while pi < p.count && p[pi] == "*" { pi += 1 }
        return pi == p.count
    }

    private func matchedModels(on p: ProviderRecord, target: String) -> [String] {
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return [] }
        let models = p.models ?? []
        if trimmed.contains("*") || trimmed.contains("?") {
            let clean = normalizeModelID(trimmed)
            return models.filter {
                wildcardMatches(pattern: trimmed, text: $0) ||
                wildcardMatches(pattern: clean, text: normalizeModelID($0))
            }
        }
        if let exact = models.first(where: { $0 == trimmed || $0.caseInsensitiveCompare(trimmed) == .orderedSame }) {
            return [exact]
        }
        let clean = normalizeModelID(trimmed)
        if let norm = models.first(where: { normalizeModelID($0).caseInsensitiveCompare(clean) == .orderedSame }) {
            return [norm]
        }
        return []
    }

    private func formatExceptionSummary(_ exc: RouteException) -> String {
        let p = (exc.provider ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let m = (exc.model ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if !p.isEmpty && !m.isEmpty { return "\(displayName(for: p)) / \(m)" }
        if !p.isEmpty { return displayName(for: p) }
        return m
    }

    private func targetTooltip(_ t: RouteTargetStatus) -> String {
        let excSuffix: String = {
            guard let excs = t.exceptions, !excs.isEmpty else { return "" }
            return " · Exceptions: " + excs.map { formatExceptionSummary($0) }.joined(separator: ", ")
        }()
        if t.enabled == false {
            return model.t("routes.reason_disabled", fallback: "Paused in route") + excSuffix
        }
        if t.frozen == true {
            let base = targetReasonLabel("frozen", remainingMS: t.frozenRemainingMS)
            if let fr = t.frozenReason, !fr.isEmpty, !base.contains(fr) {
                return "\(base) · \(fr)\(excSuffix)"
            }
            return base + excSuffix
        }
        if let mp = t.matchedProviders, !mp.isEmpty {
            let names = mp.map { displayName(for: $0) }.joined(separator: ", ")
            let matched = model.t("routes.tip_matched_providers", fallback: "Active providers: {{providers}}")
                .replacingOccurrences(of: "{{providers}}", with: names)
            if t.available == true {
                return matched + excSuffix
            }
            let reason = targetReasonLabel(t.reason, remainingMS: t.frozenRemainingMS)
            return (reason.isEmpty ? matched : "\(matched) · \(reason)") + excSuffix
        }
        let reasonCode = (t.reason ?? "").lowercased()
        let targetModel = (t.model ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if !targetModel.isEmpty && (t.provider ?? "").isEmpty {
            if reasonCode == "no_matching_provider" && t.freeMode == "provider" {
                let nonFreeOffering = activeProviders
                    .filter { p in
                        let hits = matchedModels(on: p, target: targetModel)
                        guard !hits.isEmpty else { return false }
                        if p.free == true { return false }
                        return !hits.contains(where: { isModelReallyFree(provider: p, modelID: $0) })
                    }
                    .map { displayName(for: $0.name) }
                if !nonFreeOffering.isEmpty {
                    return "Neither the provider nor the model is marked Free. Offered by: \(nonFreeOffering.joined(separator: ", ")) (toggle Free on the provider or model, or switch to Any provider)."
                }
            } else if reasonCode == "no_matching_provider" && t.freeMode == "model" {
                let nonFreeOffering = activeProviders
                    .filter { p in
                        let hits = matchedModels(on: p, target: targetModel)
                        guard !hits.isEmpty else { return false }
                        return !hits.contains(where: { isModelReallyFree(provider: p, modelID: $0) })
                    }
                    .map { displayName(for: $0.name) }
                if !nonFreeOffering.isEmpty {
                    return "No active provider marks this model as free. Offered by: \(nonFreeOffering.joined(separator: ", "))."
                }
            } else if reasonCode == "model_disabled" {
                let disabledOn = activeProviders
                    .filter { p in
                        let hits = matchedModels(on: p, target: targetModel)
                        guard !hits.isEmpty else { return false }
                        if t.freeMode == "provider" {
                            return p.free == true || hits.contains(where: { isModelReallyFree(provider: p, modelID: $0) })
                        }
                        if t.freeMode == "model" {
                            return hits.contains(where: { isModelReallyFree(provider: p, modelID: $0) })
                        }
                        return true
                    }
                    .map { displayName(for: $0.name) }
                if !disabledOn.isEmpty {
                    return "Model is disabled on: \(disabledOn.joined(separator: ", "))."
                }
            }
        }
        let reason = targetReasonLabel(t.reason, remainingMS: t.frozenRemainingMS)
        if !reason.isEmpty {
            return reason
        }
        if let nested = t.route, !nested.isEmpty {
            return model.t("routes.hint_route_target", fallback: "Expands to this route's target chain")
        }
        if let p = t.provider, !p.isEmpty {
            return displayName(for: p)
        }
        return ""
    }

    private func expandChip(_ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.slate100(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Empty Starter Cards

    private var emptyStarterCards: some View {
        HStack(spacing: 12) {
            starterCard(
                title: model.t("routes.card_scene_title", fallback: "New Scene Route"),
                subtitle: model.t("routes.card_scene_desc", fallback: "Create a named alias like coding, fast, or reasoning backed by an ordered failover chain."),
                icon: "arrow.triangle.branch",
                color: LapwingTheme.violet500
            ) {
                openCreateDrawer(mode: .scene)
            }
            starterCard(
                title: model.t("routes.card_redirect_title", fallback: "Redirect Model ID"),
                subtitle: model.t("routes.card_redirect_desc", fallback: "Intercept requests for a specific model ID and transparently reroute them to your preferred targets."),
                icon: "arrow.left.arrow.right",
                color: LapwingTheme.sky
            ) {
                openCreateDrawer(mode: .redirect)
            }
        }
    }

    private func starterCard(title: String, subtitle: String, icon: String, color: Color, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(alignment: .leading, spacing: 8) {
                ZStack {
                    RoundedRectangle(cornerRadius: 10)
                        .fill(LapwingTheme.tint100(color, scheme))
                        .frame(width: 34, height: 34)
                    Image(systemName: icon)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(color, scheme))
                }
                Text(title)
                    .font(.system(size: 13.5, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(subtitle)
                    .font(.system(size: 11.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .multilineTextAlignment(.leading)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(16)
            .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [5, 4])))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Collapsible Global Routing Policy Card

    private var globalPolicyCard: some View {
        let affinity = model.config?.config.affinityPolicy ?? "sticky"
        let autoFallback = model.config?.config.autoFallback ?? true

        return LapwingCard(padding: 0, cornerRadius: 14) {
            VStack(alignment: .leading, spacing: 0) {
                Button {
                    withAnimation(.easeInOut(duration: 0.16)) { policyExpanded.toggle() }
                } label: {
                    HStack(spacing: 10) {
                        Image(systemName: "slider.horizontal.3")
                            .font(.system(size: 13))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                        Text(model.t("routes.global_policy_title", fallback: "Global routing policy"))
                            .font(.system(size: 13, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        StatusPill(text: defaultModel, color: LapwingTheme.violet500)
                        StatusPill(text: affinityLabel(affinity), color: LapwingTheme.mutedText(scheme))
                        Spacer()
                        Image(systemName: policyExpanded ? "chevron.up" : "chevron.down")
                            .font(.system(size: 11, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .padding(.horizontal, 16)
                    .padding(.vertical, 13)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                if policyExpanded {
                    Divider().background(LapwingTheme.borderSubtle(scheme))
                    VStack(alignment: .leading, spacing: 14) {
                        HStack(alignment: .top, spacing: 14) {
                            // Default Model picker
                            VStack(alignment: .leading, spacing: 5) {
                                HStack {
                                    Text(model.t("settings.lbl_default_model", fallback: "Default Model"))
                                        .font(.system(size: 11.5, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                    Spacer()
                                    if defaultModel != "auto" {
                                        Button(model.t("routes.btn_reset_auto", fallback: "Reset to auto")) {
                                            Task { await model.setDefaultModel("auto") }
                                        }
                                        .buttonStyle(.plain)
                                        .font(.system(size: 11, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                                    }
                                }
                                Button {
                                    defaultModelPickerOpen = true
                                } label: {
                                    HStack(spacing: 6) {
                                        Image(systemName: defaultModel == "auto" ? "sparkles" : "cpu")
                                            .font(.system(size: 12))
                                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                                        Text(defaultModel)
                                            .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                            .foregroundStyle(LapwingTheme.text900(scheme))
                                            .lineLimit(1)
                                        Spacer()
                                        Image(systemName: "chevron.right")
                                            .font(.system(size: 10.5, weight: .semibold))
                                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    }
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 7)
                                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                }
                                .buttonStyle(.plain)
                                Text(model.t("models.default_model_modal_desc", fallback: "Used when clients omit a model or request auto."))
                                    .font(.system(size: 10.5))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            // Session Affinity picker
                            VStack(alignment: .leading, spacing: 5) {
                                Text(model.t("settings.lbl_affinity", fallback: "Session Affinity"))
                                    .font(.system(size: 11.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                Picker("", selection: Binding(
                                    get: { affinity },
                                    set: { val in Task { await updatePolicy { $0.affinityPolicy = val } } }
                                )) {
                                    Text(model.t("settings.opt_sticky", fallback: "Sticky (Same provider for prompt cache)")).tag("sticky")
                                    Text(model.t("settings.opt_least_latency", fallback: "Lowest Latency")).tag("lowest_latency")
                                    Text(model.t("settings.opt_round_robin", fallback: "Round Robin")).tag("round_robin")
                                }
                                .labelsHidden()
                                .frame(maxWidth: .infinity, alignment: .leading)
                                Text("Controls how the built-in auto pool selects healthy targets.")
                                    .font(.system(size: 10.5))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }

                        HStack(spacing: 8) {
                            LapwingCheckbox(
                                checked: Binding(
                                    get: { autoFallback },
                                    set: { val in Task { await updatePolicy { $0.autoFallback = val } } }
                                )
                            )
                            Text(model.t("settings.chk_auto_fallback", fallback: "Automatically fail over to another healthy model when the primary target returns 429 or upstream errors"))
                                .font(.system(size: 12))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                        }
                    }
                    .padding(16)
                }
            }
        }
    }

    // MARK: - Slide-Over Route Editor Drawer (matching `go_ref/04b_new_route_modal.png`)

    private var routeEditorDrawer: some View {
        SlideOverDrawer(width: 672, onClose: { if !drawerSaving { drawerOpen = false } }) {
            VStack(spacing: 0) {
                // Drawer Header
                HStack(spacing: 11) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .fill(LapwingTheme.tint100(!editingBuiltin && draftMode == .redirect ? LapwingTheme.sky : LapwingTheme.violet500, scheme))
                            .frame(width: 34, height: 34)
                        Image(systemName: editingBuiltin ? "sparkles" : (draftMode == .redirect ? "arrow.left.arrow.right" : "arrow.triangle.branch"))
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(!editingBuiltin && draftMode == .redirect ? LapwingTheme.sky : LapwingTheme.violet500, scheme))
                    }
                    VStack(alignment: .leading, spacing: 2) {
                        Text(
                            editingBuiltin
                                ? model.t("routes.drawer_auto_title", fallback: "Configure Built-in Route (auto)")
                                : (editingOriginalID != nil ? model.t("routes.drawer_edit_title", fallback: "Edit Custom Route") : model.t("routes.drawer_new_title", fallback: "New Custom Route"))
                        )
                        .font(.system(size: 14.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                        Text(
                            editingBuiltin
                                ? model.t("routes.drawer_auto_subtitle", fallback: "Choose smart pool routing or override auto with an explicit target chain.")
                                : (draftMode == .redirect
                                   ? model.t("routes.drawer_redirect_subtitle", fallback: "Redirect an existing model ID to your own failover chain.")
                                   : model.t("routes.drawer_custom_subtitle", fallback: "Clients call this route ID as the model field in /v1 requests."))
                        )
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button {
                        if !drawerSaving { drawerOpen = false }
                    } label: {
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

                // Body
                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        if let err = drawerError {
                            HStack(alignment: .top, spacing: 8) {
                                Image(systemName: "exclamationmark.circle.fill")
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                Text(err)
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                Spacer()
                            }
                            .padding(11)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 1))
                        }

                        // Mode Switcher on create
                        if !editingBuiltin && editingOriginalID == nil {
                            HStack(spacing: 2) {
                                modeTab(.scene, model.t("routes.mode_scene", fallback: "Scene Route"), icon: "arrow.triangle.branch", tint: LapwingTheme.violet500)
                                modeTab(.redirect, model.t("routes.mode_redirect", fallback: "Model Redirect"), icon: "arrow.left.arrow.right", tint: LapwingTheme.sky)
                            }
                            .padding(3)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))
                        }

                        // Route ID & Description 2-col row
                        HStack(alignment: .top, spacing: 14) {
                            VStack(alignment: .leading, spacing: 5) {
                                Text(draftMode == .redirect && !editingBuiltin ? model.t("routes.lbl_redirect_source", fallback: "Source Model ID") : model.t("routes.lbl_route_id", fallback: "Route ID"))
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                TextField(
                                    draftMode == .redirect ? model.t("routes.ph_redirect_source", fallback: "e.g. gpt-4o") : model.t("routes.ph_scene_id", fallback: "e.g. coding, fast, reasoning"),
                                    text: $draftID
                                )
                                .textFieldStyle(.plain)
                                .font(.system(size: 12.5, design: .monospaced))
                                .disabled(editingBuiltin)
                                .padding(.horizontal, 11)
                                .padding(.vertical, 8)
                                .background(RoundedRectangle(cornerRadius: 10).fill(editingBuiltin ? LapwingTheme.slate100(scheme) : LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(editingBuiltin ? LapwingTheme.border(scheme) : LapwingTheme.violet500.opacity(0.65), lineWidth: editingBuiltin ? 1 : 1.25))
                                .onChange(of: draftID) { _, _ in
                                    if drawerError != nil { drawerError = nil }
                                }

                                if draftOverridesModel {
                                    Text(model.t("routes.warn_overrides_model", fallback: "This ID matches an active real model and will override it."))
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                                } else {
                                    Text(editingBuiltin ? model.t("routes.hint_auto_id_locked", fallback: "Built-in route ID cannot be changed.") : model.t("routes.hint_route_id", fallback: "Printable characters without spaces; exposed in /v1/models."))
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                }

                                if !editingBuiltin && editingOriginalID == nil && draftMode == .scene {
                                    let existing = Set(model.routes.map { $0.id.lowercased() })
                                    let ideas = ideaSuggestions.filter { !existing.contains($0) }
                                    if !ideas.isEmpty {
                                        HStack(spacing: 5) {
                                            Text(model.t("routes.suggested_names_label", fallback: "Ideas:"))
                                                .font(.system(size: 10.5))
                                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                            ForEach(ideas, id: \.self) { idea in
                                                Button(idea) { draftID = idea }
                                                    .buttonStyle(.plain)
                                                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                                                    .foregroundStyle(draftID == idea ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.mutedText(scheme))
                                                    .padding(.horizontal, 6.5)
                                                    .padding(.vertical, 2.5)
                                                    .background(RoundedRectangle(cornerRadius: 6).fill(draftID == idea ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : LapwingTheme.slate100(scheme)))
                                            }
                                        }
                                        .padding(.top, 2)
                                    }
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            VStack(alignment: .leading, spacing: 5) {
                                Text(model.t("routes.lbl_description", fallback: "Description (optional)"))
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text700(scheme))
                                TextField(model.t("routes.ph_description", fallback: "Short note for this route"), text: $draftDescription)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 12.5))
                                    .padding(.horizontal, 11)
                                    .padding(.vertical, 8)
                                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.panel(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }

                        // Routing Strategy cards
                        VStack(alignment: .leading, spacing: 8) {
                            Text(model.t("routes.lbl_strategy", fallback: "Routing Strategy"))
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))

                            HStack(spacing: 10) {
                                if editingBuiltin {
                                    strategyCard(
                                        id: "auto_pool",
                                        title: model.t("routes.strategy_auto_pool", fallback: "Smart Auto Pool"),
                                        icon: "sparkles",
                                        desc: model.t("routes.strategy_auto_pool_desc", fallback: "Automatically picks across all verified models in active providers.")
                                    )
                                }
                                strategyCard(
                                    id: "priority",
                                    title: model.t("routes.strategy_priority", fallback: "Priority Failover"),
                                    icon: "arrow.triangle.branch",
                                    desc: model.t("routes.strategy_priority_desc", fallback: "Tries enabled targets in order and falls over to the next target on rate limits, errors, or cooldown.")
                                )
                                strategyCard(
                                    id: "round_robin",
                                    title: model.t("routes.strategy_round_robin", fallback: "Round Robin"),
                                    icon: "shuffle",
                                    desc: model.t("routes.strategy_round_robin_desc", fallback: "Distributes requests evenly across healthy enabled targets and fails over to remaining targets on error.")
                                )
                            }
                        }

                        // Minimum Context Window
                        VStack(alignment: .leading, spacing: 6) {
                            Text(model.t("routes.lbl_min_context", fallback: "Minimum Context Window (optional)"))
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))

                            HStack(spacing: 8) {
                                TextField(model.t("routes.ph_min_context", fallback: "e.g. 128000, 128k, 1m (blank = no limit)"), text: $draftMinContext)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 12, design: .monospaced))
                                    .padding(.horizontal, 11)
                                    .padding(.vertical, 7)
                                    .frame(width: 240)
                                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                                HStack(spacing: 5) {
                                    ForEach([("Off", ""), ("32K", "32000"), ("64K", "64000"), ("128K", "128000"), ("200K", "200000"), ("256K", "256000"), ("1M", "1000000")], id: \.0) { label, val in
                                        let active = (parseMinContext(draftMinContext) ?? 0) == (Int(val) ?? 0)
                                        Button(label) {
                                            draftMinContext = val
                                        }
                                        .buttonStyle(.plain)
                                        .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                                        .foregroundStyle(active ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.mutedText(scheme))
                                        .padding(.horizontal, 7)
                                        .padding(.vertical, 4)
                                        .background(RoundedRectangle(cornerRadius: 6).fill(active ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : LapwingTheme.slate100(scheme)))
                                    }
                                }
                            }

                            Text(model.t("routes.hint_min_context", fallback: "Models below this context window (or with unknown context) are skipped, and the route's reported context updates automatically."))
                                .font(.system(size: 10.5))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }

                        // Target Model Chain editor
                        if !(editingBuiltin && draftStrategy == "auto_pool") {
                            VStack(alignment: .leading, spacing: 10) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("\(model.t("routes.lbl_targets", fallback: "Target Model Chain")) (\(draftTargets.count))")
                                        .font(.system(size: 12, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                    Text(model.t("routes.hint_targets", fallback: "Pick a specific provider or leave as Any active provider, then select or enter a local model ID."))
                                        .font(.system(size: 11))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                }

                                VStack(spacing: 8) {
                                    ForEach(Array(draftTargets.enumerated()), id: \.element.uid) { idx, _ in
                                        targetRowEditor(index: idx)
                                    }
                                }

                                HStack(spacing: 10) {
                                    Button {
                                        draftTargets.append(DraftTarget(kind: .provider))
                                    } label: {
                                        HStack(spacing: 5) {
                                            Image(systemName: "plus")
                                            Text(model.t("routes.btn_add_target", fallback: "Add target model"))
                                        }
                                        .font(.system(size: 11.5, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                        .frame(maxWidth: .infinity)
                                        .padding(.vertical, 9)
                                        .background(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4, 3])))
                                    }
                                    .buttonStyle(.plain)

                                    Button {
                                        let firstNested = existingRouteIDsForPicker.first ?? ""
                                        draftTargets.append(DraftTarget(kind: .route, route: firstNested))
                                    } label: {
                                        HStack(spacing: 5) {
                                            Image(systemName: "arrow.triangle.branch")
                                            Text(model.t("routes.btn_add_route_target", fallback: "Add route target"))
                                        }
                                        .font(.system(size: 11.5, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.text700(scheme))
                                        .frame(maxWidth: .infinity)
                                        .padding(.vertical, 9)
                                        .background(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4, 3])))
                                    }
                                    .buttonStyle(.plain)
                                }

                                // Info note
                                HStack(alignment: .top, spacing: 8) {
                                    Image(systemName: "info.circle")
                                        .font(.system(size: 12.5))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        .padding(.top, 1)
                                    Text(model.t("routes.strict_chain_note", fallback: "Requests matching this route strictly follow the enabled targets above. If all targets are disabled or unavailable, the gateway returns an error instead of silently falling back to unrelated models."))
                                        .font(.system(size: 11))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                .padding(12)
                                .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme).opacity(0.75)))
                                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 1))
                            }
                        }
                    }
                    .padding(.horizontal, 22)
                    .padding(.vertical, 18)
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Footer
                HStack(spacing: 10) {
                    Spacer()
                    Button(model.t("common.cancel", fallback: "Cancel")) {
                        if !drawerSaving { drawerOpen = false }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(drawerSaving)

                    Button(drawerSaving ? model.t("common.saving", fallback: "Saving…") : model.t("routes.btn_save", fallback: "Save Route")) {
                        Task { await saveDrawerRoute() }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(drawerSaving)
                }
                .padding(.horizontal, 22)
                .padding(.vertical, 13)
                .background(LapwingTheme.surface(scheme).opacity(0.55))
            }
        }
    }

    private func modeTab(_ mode: DraftMode, _ title: String, icon: String, tint: Color) -> some View {
        let active = draftMode == mode
        return Button {
            draftMode = mode
        } label: {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(LapwingTheme.labelColor(tint, scheme))
                Text(title)
                    .font(.system(size: 12, weight: active ? .semibold : .medium))
                    .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 7)
            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.panel(scheme) : Color.clear))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(active ? LapwingTheme.border(scheme) : Color.clear, lineWidth: 0.75))
        }
        .buttonStyle(.plain)
    }

    private func strategyCard(id: String, title: String, icon: String, desc: String) -> some View {
        let active = draftStrategy == id
        return Button {
            draftStrategy = id
            if id != "auto_pool" && draftTargets.isEmpty {
                draftTargets = [DraftTarget(kind: .provider)]
            }
        } label: {
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 6) {
                    Image(systemName: icon)
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(active ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.mutedText(scheme))
                    Text(title)
                        .font(.system(size: 12.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                }
                Text(desc)
                    .font(.system(size: 11))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .multilineTextAlignment(.leading)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
            .background(RoundedRectangle(cornerRadius: 12).fill(active ? LapwingTheme.tint50(LapwingTheme.violet500, scheme) : LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(active ? LapwingTheme.violet500.opacity(0.7) : LapwingTheme.border(scheme), lineWidth: active ? 1.25 : 1))
        }
        .buttonStyle(.plain)
    }

    private func targetRowEditor(index: Int) -> some View {
        let target = draftTargets[index]
        let pickerValue: String = {
            if !target.provider.isEmpty { return target.provider }
            if target.freeMode == "model" { return Self.freeModeModelValue }
            if target.freeMode == "provider" { return Self.freeModeProviderValue }
            return ""
        }()

        let availableModels = candidateModels(provider: target.provider, freeMode: target.freeMode)

        return HStack(spacing: 8) {
            // Index badge
            Text("\(index + 1)")
                .font(.system(size: 11, weight: .bold, design: .monospaced))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .frame(width: 24, height: 24)
                .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.slate100(scheme)))

            // Up/Down arrows
            VStack(spacing: 1) {
                Button {
                    guard index > 0 else { return }
                    draftTargets.swapAt(index, index - 1)
                } label: {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 8.5, weight: .bold))
                        .foregroundStyle(index > 0 ? LapwingTheme.text700(scheme) : LapwingTheme.mutedText(scheme).opacity(0.35))
                        .frame(width: 16, height: 12)
                }
                .buttonStyle(.plain)
                .disabled(index == 0)
                .help(model.t("routes.tip_move_up", fallback: "Move up"))

                Button {
                    guard index < draftTargets.count - 1 else { return }
                    draftTargets.swapAt(index, index + 1)
                } label: {
                    Image(systemName: "arrow.down")
                        .font(.system(size: 8.5, weight: .bold))
                        .foregroundStyle(index < draftTargets.count - 1 ? LapwingTheme.text700(scheme) : LapwingTheme.mutedText(scheme).opacity(0.35))
                        .frame(width: 16, height: 12)
                }
                .buttonStyle(.plain)
                .disabled(index >= draftTargets.count - 1)
                .help(model.t("routes.tip_move_down", fallback: "Move down"))
            }

            VStack(alignment: .leading, spacing: 7) {
                // Provider | Route pill toggle + Exception button
                HStack(spacing: 8) {
                    HStack(spacing: 2) {
                        kindToggle(index: index, kind: .provider, label: model.t("routes.target_kind_provider", fallback: "Provider"))
                        kindToggle(index: index, kind: .route, label: model.t("routes.target_kind_route", fallback: "Route"))
                    }
                    .padding(2)
                    .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.slate100(scheme)))

                    Button {
                        draftTargets[index].exceptions.append(DraftException())
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "arrow.turn.down.right")
                                .font(.system(size: 9.5, weight: .bold))
                            Text(model.t("routes.btn_exception", fallback: "Exception"))
                                .font(.system(size: 10.5, weight: .semibold))
                        }
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 0.75))
                    }
                    .buttonStyle(.plain)
                    .help(model.t("routes.tip_add_exception", fallback: "Exclude a specific provider or model/wildcard from this target"))
                }

                if target.kind == .provider {
                    HStack(spacing: 8) {
                        Picker("", selection: Binding(
                            get: { pickerValue },
                            set: { val in
                                let nextProvider: String
                                let nextFreeMode: String
                                if val == Self.freeModeModelValue {
                                    nextProvider = ""
                                    nextFreeMode = "model"
                                } else if val == Self.freeModeProviderValue {
                                    nextProvider = ""
                                    nextFreeMode = "provider"
                                } else {
                                    nextProvider = val
                                    nextFreeMode = ""
                                }
                                draftTargets[index].provider = nextProvider
                                draftTargets[index].freeMode = nextFreeMode
                                // Preserve the typed/selected model across provider and free-mode
                                // switches (matches web/src/pages/Routes.tsx:2627-2635). Only
                                // prefill when empty and a specific provider has a single model.
                                let curModel = draftTargets[index].model.trimmingCharacters(in: .whitespacesAndNewlines)
                                if curModel.isEmpty && !nextProvider.isEmpty {
                                    let nextCandidates = candidateModels(provider: nextProvider, freeMode: nextFreeMode)
                                    if nextCandidates.count == 1 {
                                        draftTargets[index].model = nextCandidates[0]
                                    }
                                }
                            }
                        )) {
                            Text(model.t("routes.any_provider_opt", fallback: "Any active provider (auto)")).tag("")
                            Text(model.t("routes.really_free_opt", fallback: "Really free models only")).tag(Self.freeModeModelValue)
                            Text(model.t("routes.any_free_opt", fallback: "Any free provider")).tag(Self.freeModeProviderValue)
                            Divider()
                            ForEach(activeProviders, id: \.name) { p in
                                Text(displayName(for: p.name)).tag(p.name)
                            }
                            if !inactiveProviders.isEmpty {
                                Divider()
                                ForEach(inactiveProviders, id: \.name) { p in
                                    Text("\(displayName(for: p.name)) (\(model.t("routes.provider_inactive_tag", fallback: "inactive")))").tag(p.name)
                                }
                            }
                            if !target.provider.isEmpty && !providers.contains(where: { $0.name.lowercased() == target.provider.lowercased() }) {
                                Divider()
                                Text("\(target.provider) (\(model.t("routes.provider_inactive_tag", fallback: "inactive")))").tag(target.provider)
                            }
                        }
                        .labelsHidden()
                        .frame(width: 210)

                        HStack(spacing: 4) {
                            TextField(model.t("routes.ph_target_model", fallback: "Model ID or wildcard (e.g. *deepseek*free*)"), text: Binding(
                                get: { draftTargets[index].model },
                                set: { draftTargets[index].model = $0 }
                            ))
                            .textFieldStyle(.plain)
                            .font(.system(size: 11.5, design: .monospaced))

                            if !availableModels.isEmpty {
                                Menu {
                                    ForEach(availableModels, id: \.self) { mid in
                                        Button(mid) { draftTargets[index].model = mid }
                                    }
                                } label: {
                                    Image(systemName: "chevron.down")
                                        .font(.system(size: 9.5, weight: .bold))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                                .menuStyle(.borderlessButton)
                                .menuIndicator(.hidden)
                                .frame(width: 18)
                            }
                        }
                        .padding(.horizontal, 9)
                        .padding(.vertical, 6)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.9))
                    }
                } else {
                    VStack(alignment: .leading, spacing: 3) {
                        Picker("", selection: Binding(
                            get: { draftTargets[index].route },
                            set: { draftTargets[index].route = $0 }
                        )) {
                            Text(model.t("routes.ph_target_route", fallback: "Select target route…")).tag("")
                            ForEach(existingRouteIDsForPicker, id: \.self) { rid in
                                Text(rid).tag(rid)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: .infinity, alignment: .leading)
                        Text(model.t("routes.hint_route_target", fallback: "Expands to this route's target chain"))
                            .font(.system(size: 10))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }

                if !target.exceptions.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(Array(target.exceptions.enumerated()), id: \.element.id) { excIdx, exc in
                            let excModels = candidateModels(provider: exc.provider, freeMode: "")
                            HStack(spacing: 7) {
                                Image(systemName: "arrow.turn.down.right")
                                    .font(.system(size: 11, weight: .bold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                    .padding(.leading, 4)

                                Picker("", selection: Binding(
                                    get: { draftTargets[index].exceptions[excIdx].provider },
                                    set: { draftTargets[index].exceptions[excIdx].provider = $0 }
                                )) {
                                    Text(model.t("routes.exception_any_provider", fallback: "Any provider")).tag("")
                                    Divider()
                                    ForEach(activeProviders, id: \.name) { p in
                                        Text(displayName(for: p.name)).tag(p.name)
                                    }
                                    if !inactiveProviders.isEmpty {
                                        Divider()
                                        ForEach(inactiveProviders, id: \.name) { p in
                                            Text("\(displayName(for: p.name)) (\(model.t("routes.provider_inactive_tag", fallback: "inactive")))").tag(p.name)
                                        }
                                    }
                                }
                                .labelsHidden()
                                .frame(width: 175)

                                HStack(spacing: 4) {
                                    TextField(model.t("routes.ph_exception_model", fallback: "Any model (or wildcard)"), text: Binding(
                                        get: { draftTargets[index].exceptions[excIdx].model },
                                        set: { draftTargets[index].exceptions[excIdx].model = $0 }
                                    ))
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 11, design: .monospaced))

                                    if !excModels.isEmpty {
                                        Menu {
                                            ForEach(excModels, id: \.self) { mid in
                                                Button(mid) { draftTargets[index].exceptions[excIdx].model = mid }
                                            }
                                        } label: {
                                            Image(systemName: "chevron.down")
                                                .font(.system(size: 9, weight: .bold))
                                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        }
                                        .menuStyle(.borderlessButton)
                                        .menuIndicator(.hidden)
                                        .frame(width: 16)
                                    }
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 0.8))

                                Button {
                                    draftTargets[index].exceptions.remove(at: excIdx)
                                } label: {
                                    Image(systemName: "trash")
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        .padding(4)
                                }
                                .buttonStyle(.plain)
                                .help(model.t("common.remove", fallback: "Remove exception"))
                            }
                            .padding(.vertical, 4)
                            .padding(.horizontal, 6)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme).opacity(0.6)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme).opacity(0.75), lineWidth: 0.7))
                        }
                    }
                    .padding(.top, 2)
                }
            }

            LapwingSwitch(
                isOn: Binding(
                    get: { draftTargets[index].enabled },
                    set: { draftTargets[index].enabled = $0 }
                ),
                activeColor: LapwingTheme.emerald
            )
            .help(
                draftTargets[index].enabled
                    ? model.t("routes.tip_disable_target", fallback: "Pause target without removing it")
                    : model.t("routes.tip_enable_target", fallback: "Enable target")
            )

            Button {
                if draftTargets.count > 1 {
                    draftTargets.remove(at: index)
                } else {
                    draftTargets[0] = DraftTarget(kind: .provider)
                }
            } label: {
                Image(systemName: "trash")
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .padding(5)
            }
            .buttonStyle(.plain)
            .help(model.t("common.remove", fallback: "Remove target"))
        }
        .padding(11)
        .background(RoundedRectangle(cornerRadius: 12).fill(LapwingTheme.surface(scheme).opacity(0.85)))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.9))
    }

    private func kindToggle(index: Int, kind: TargetKind, label: String) -> some View {
        let active = draftTargets[index].kind == kind
        return Button(label) {
            draftTargets[index].kind = kind
        }
        .buttonStyle(.plain)
        .font(.system(size: 10.5, weight: active ? .bold : .medium))
        .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
        .padding(.horizontal, 9)
        .padding(.vertical, 3)
        .background(RoundedRectangle(cornerRadius: 5).fill(active ? LapwingTheme.panel(scheme) : Color.clear))
    }

    // MARK: - Helpers & Actions

    private var ideaSuggestions: [String] {
        switch activeTab {
        case .image: return ["image-fast", "poster-hd", "icon-gen"]
        case .audio: return ["voice-cn", "music-pro", "stt-fast"]
        case .video: return ["video-hd", "video-fast"]
        case .chat: return ["coding", "fast", "reasoning"]
        }
    }

    private func matchesSearch(_ route: RouteStatus) -> Bool {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if q.isEmpty { return true }
        return route.id.lowercased().contains(q)
    }

    private func strategyDisplay(_ strategy: String) -> String {
        switch strategy {
        case "auto_pool": return model.t("routes.strategy_auto_pool", fallback: "Smart Auto Pool")
        case "round_robin": return model.t("routes.strategy_round_robin", fallback: "Round Robin")
        default: return model.t("routes.strategy_priority", fallback: "Priority Failover")
        }
    }

    private func affinityLabel(_ policy: String) -> String {
        switch policy {
        case "lowest_latency": return model.t("routes.affinity_latency_short", fallback: "Lowest Latency")
        case "round_robin": return model.t("routes.affinity_rr_short", fallback: "Round Robin")
        default: return model.t("routes.affinity_sticky_short", fallback: "Sticky")
        }
    }

    private func pillWithIcon(_ text: String, icon: String) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon).font(.system(size: 9.5))
            Text(text).font(.system(size: 10.5, weight: .semibold)).lineLimit(1)
        }
        .foregroundStyle(LapwingTheme.mutedText(scheme))
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(Capsule().fill(LapwingTheme.slate100(scheme)))
        .overlay(Capsule().strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
        .fixedSize()
    }

    private func copyButton(_ id: String) -> some View {
        Button {
            model.copyToClipboard(id)
            copiedID = id
            DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                if copiedID == id { copiedID = nil }
            }
        } label: {
            Image(systemName: copiedID == id ? "checkmark" : "doc.on.doc")
                .font(.system(size: 11))
                .foregroundStyle(copiedID == id ? LapwingTheme.emerald : LapwingTheme.mutedText(scheme))
                .padding(4)
        }
        .buttonStyle(.plain)
        .help(model.t("routes.tip_copy_id", fallback: "Copy route ID"))
    }

    private func defaultEndpoint(for tab: ModalityTab, audio: AudioScope) -> String {
        switch tab {
        case .image: return "/v1/images/generations"
        case .video: return "/v1/videos"
        case .audio:
            switch audio {
            case .audio_tts: return "/v1/audio/speech"
            case .audio_stt: return "/v1/audio/transcriptions"
            case .music: return "/v1/audio/music"
            }
        case .chat: return "/v1/chat/completions"
        }
    }

    private func buildRouteCurl(routeID: String, tab: ModalityTab) -> String {
        let port = model.health?.port ?? model.config?.config.port ?? "8399"
        let base = "http://127.0.0.1:\(port)"
        let endpoint = defaultEndpoint(for: tab, audio: audioScope)
        switch tab {
        case .image:
            return "curl '\(base)\(endpoint)' -H 'Content-Type: application/json' -d '{\"model\":\"\(routeID)\",\"prompt\":\"A minimalist purple lapwing icon\",\"size\":\"1024x1024\"}'"
        case .video:
            return "curl '\(base)\(endpoint)' -H 'Content-Type: application/json' -d '{\"model\":\"\(routeID)\",\"prompt\":\"A sleek purple bird soaring over misty mountains\",\"duration\":5}'"
        case .audio:
            if audioScope == .audio_stt {
                return "curl '\(base)\(endpoint)' --form-string 'model=\(routeID)' -F 'file=@sample.wav'"
            }
            if audioScope == .music {
                return "curl '\(base)\(endpoint)' -H 'Content-Type: application/json' -d '{\"model\":\"\(routeID)\",\"prompt\":\"Warm lo-fi synth beat\",\"duration\":30}'"
            }
            return "curl '\(base)\(endpoint)' -H 'Content-Type: application/json' -d '{\"model\":\"\(routeID)\",\"input\":\"Hello from OpenLapwing\",\"voice\":\"alloy\"}' --output speech.mp3"
        default:
            return "curl '\(base)\(endpoint)' -H 'Content-Type: application/json' -d '{\"model\":\"\(routeID)\",\"messages\":[{\"role\":\"user\",\"content\":\"Hi\"}]}'"
        }
    }

    private func isModelReallyFree(provider p: ProviderRecord, modelID: String) -> Bool {
        if let override = p.modelFree?[modelID] {
            return override
        }
        if modelID.lowercased().contains("free") {
            return true
        }
        if let price = p.modelPricing?[modelID] {
            let vals = [price.inputPer1M, price.outputPer1M].compactMap { $0 }
            if !vals.isEmpty {
                return vals.allSatisfy { $0 == 0 }
            }
        }
        return false
    }

    private func candidateModels(provider: String, freeMode: String) -> [String] {
        var seen: Set<String> = []
        var list: [String] = []
        let targetProviders: [ProviderRecord]
        if !provider.isEmpty {
            targetProviders = providers.filter { $0.name.lowercased() == provider.lowercased() }
        } else {
            targetProviders = activeProviders
        }

        for p in targetProviders {
            for m in p.models ?? [] {
                let trimmed = m.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !trimmed.isEmpty, !seen.contains(trimmed) else { continue }
                if let st = p.modelStatus?[trimmed], (!st.available || st.disabled == true) { continue }
                if freeMode == "model" && !isModelReallyFree(provider: p, modelID: trimmed) { continue }
                if freeMode == "provider" && p.free != true && !isModelReallyFree(provider: p, modelID: trimmed) { continue }
                seen.insert(trimmed)
                list.append(trimmed)
            }
        }
        return list.sorted()
    }

    private func parseMinContext(_ raw: String) -> Int? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
            .replacingOccurrences(of: ",", with: "")
            .replacingOccurrences(of: "_", with: "")
        guard !trimmed.isEmpty else { return nil }
        let multiplier: Double
        let numStr: String
        if trimmed.hasSuffix("m") {
            multiplier = 1_000_000
            numStr = String(trimmed.dropLast())
        } else if trimmed.hasSuffix("k") {
            multiplier = 1_000
            numStr = String(trimmed.dropLast())
        } else {
            multiplier = 1
            numStr = trimmed
        }
        guard let v = Double(numStr), v >= 0 else { return nil }
        let tokens = Int((v * multiplier).rounded())
        return tokens > 0 ? tokens : nil
    }

    private func openCreateDrawer(mode: DraftMode) {
        editingBuiltin = false
        editingOriginalID = nil
        draftMode = mode
        draftID = ""
        draftDescription = ""
        draftStrategy = "priority"
        draftEnabled = true
        draftMinContext = ""
        draftTargets = [DraftTarget(kind: .provider)]
        drawerError = nil
        drawerOpen = true
    }

    private func openBuiltinAutoDrawer(_ route: RouteStatus) {
        editingBuiltin = true
        editingOriginalID = "auto"
        draftMode = .scene
        draftID = "auto"
        draftDescription = route.description ?? ""
        draftStrategy = route.strategy ?? "auto_pool"
        draftEnabled = true
        let existingCfg = model.config?.config.routes?.first(where: { $0.id == "auto" })
        let minCtx = existingCfg?.minContext ?? route.minContext ?? 0
        draftMinContext = minCtx > 0 ? "\(minCtx)" : ""
        let targets = (existingCfg?.targets ?? []).map { t in
            DraftTarget(
                kind: (t.route?.isEmpty == false) ? .route : .provider,
                provider: t.provider ?? "",
                freeMode: t.freeMode ?? "",
                model: t.model ?? "",
                route: t.route ?? "",
                enabled: t.enabled ?? true,
                exceptions: (t.exceptions ?? []).map { DraftException(provider: $0.provider ?? "", model: $0.model ?? "") }
            )
        }
        draftTargets = targets.isEmpty ? [DraftTarget(kind: .provider)] : targets
        drawerError = nil
        drawerOpen = true
    }

    private func openEditDrawer(_ route: RouteStatus) {
        editingBuiltin = false
        editingOriginalID = route.id
        draftMode = realModelLowerSet.contains(route.id.lowercased()) ? .redirect : .scene
        draftID = route.id
        draftDescription = route.description ?? ""
        draftStrategy = route.strategy == "round_robin" ? "round_robin" : "priority"
        draftEnabled = route.enabled ?? true
        let cfg = model.config?.config.routes?.first(where: { $0.id == route.id })
        let minCtx = cfg?.minContext ?? route.minContext ?? 0
        draftMinContext = minCtx > 0 ? "\(minCtx)" : ""
        let sourceTargets = cfg?.targets ?? (route.targets ?? []).map {
            RouteTargetConfig(provider: $0.provider, model: $0.model, route: $0.route, freeMode: $0.freeMode, enabled: $0.enabled, exceptions: $0.exceptions)
        }
        draftTargets = sourceTargets.map { t in
            DraftTarget(
                kind: (t.route?.isEmpty == false) ? .route : .provider,
                provider: t.provider ?? "",
                freeMode: t.freeMode ?? "",
                model: t.model ?? "",
                route: t.route ?? "",
                enabled: t.enabled ?? true,
                exceptions: (t.exceptions ?? []).map { DraftException(provider: $0.provider ?? "", model: $0.model ?? "") }
            )
        }
        if draftTargets.isEmpty { draftTargets = [DraftTarget(kind: .provider)] }
        drawerError = nil
        drawerOpen = true
    }

    private func saveDrawerRoute() async {
        let trimmedID = editingBuiltin ? "auto" : draftID.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedID.isEmpty {
            drawerError = "Route ID is required."
            return
        }
        if trimmedID.rangeOfCharacter(from: .whitespacesAndNewlines) != nil {
            drawerError = "Route ID cannot contain spaces."
            return
        }

        let cleanedTargets: [RouteTargetConfig]
        if editingBuiltin && draftStrategy == "auto_pool" {
            cleanedTargets = []
        } else {
            var built: [RouteTargetConfig] = []
            for t in draftTargets {
                let cleanedExceptions: [RouteException] = t.exceptions.compactMap { exc in
                    let ep = exc.provider.trimmingCharacters(in: .whitespacesAndNewlines)
                    let em = exc.model.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !ep.isEmpty || !em.isEmpty else { return nil }
                    return RouteException(provider: ep.isEmpty ? nil : ep, model: em.isEmpty ? nil : em)
                }
                if t.kind == .route {
                    let r = t.route.trimmingCharacters(in: .whitespacesAndNewlines)
                    if r.isEmpty { continue }
                    if r.lowercased() == trimmedID.lowercased() {
                        drawerError = "Cycle detected: route '\(trimmedID)' cannot target itself."
                        return
                    }
                    built.append(RouteTargetConfig(route: r, enabled: t.enabled, exceptions: cleanedExceptions.isEmpty ? nil : cleanedExceptions))
                } else {
                    let m = t.model.trimmingCharacters(in: .whitespacesAndNewlines)
                    if m.isEmpty { continue }
                    built.append(RouteTargetConfig(
                        provider: t.provider.isEmpty ? nil : t.provider,
                        model: m,
                        freeMode: t.provider.isEmpty && !t.freeMode.isEmpty ? t.freeMode : nil,
                        enabled: t.enabled,
                        exceptions: cleanedExceptions.isEmpty ? nil : cleanedExceptions
                    ))
                }
            }
            if built.isEmpty {
                drawerError = "Add at least one valid target model or nested route."
                return
            }
            cleanedTargets = built
        }

        let trimmedMinCtx = draftMinContext.trimmingCharacters(in: .whitespacesAndNewlines)
        let parsedMinCtx = parseMinContext(trimmedMinCtx)
        if !trimmedMinCtx.isEmpty && parsedMinCtx == nil {
            drawerError = "Minimum context must be a positive token count (e.g. 128000, 128k, or 1m)."
            return
        }

        var list = model.config?.config.routes ?? []
        let candidate = RouteConfig(
            id: trimmedID,
            description: draftDescription.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : draftDescription.trimmingCharacters(in: .whitespacesAndNewlines),
            strategy: draftStrategy,
            enabled: editingBuiltin ? true : draftEnabled,
            minContext: parsedMinCtx,
            targets: cleanedTargets
        )

        if let orig = editingOriginalID {
            if orig != trimmedID && list.contains(where: { $0.id.lowercased() == trimmedID.lowercased() }) {
                drawerError = "Route '\(trimmedID)' already exists."
                return
            }
            if let idx = list.firstIndex(where: { $0.id == orig }) {
                list[idx] = candidate
            } else {
                list.append(candidate)
            }
        } else {
            if list.contains(where: { $0.id.lowercased() == trimmedID.lowercased() }) || trimmedID.lowercased() == "auto" {
                drawerError = "Route '\(trimmedID)' already exists."
                return
            }
            list.append(candidate)
        }

        // Client-side DFS cycle detection
        if let cycle = detectCycle(in: list) {
            drawerError = "Cycle detected in route chain: \(cycle)"
            return
        }

        drawerSaving = true
        drawerError = nil
        let err: String?
        if let orig = editingOriginalID {
            err = await model.updateRoute(originalID: orig, route: candidate)
        } else {
            err = await model.createRoute(candidate)
        }
        drawerSaving = false
        if let err {
            drawerError = err
        } else {
            drawerOpen = false
        }
    }

    private func detectCycle(in routes: [RouteConfig]) -> String? {
        var graph: [String: [String]] = [:]
        for r in routes {
            let nexts = (r.targets ?? [])
                .compactMap { $0.route?.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
            graph[r.id.lowercased()] = nexts.map { $0.lowercased() }
        }
        var visiting: Set<String> = []
        var visited: Set<String> = []

        func dfs(_ node: String, _ stack: [String]) -> String? {
            visiting.insert(node)
            for nxt in graph[node] ?? [] {
                if visiting.contains(nxt) {
                    return (stack + [nxt]).joined(separator: " → ")
                }
                if !visited.contains(nxt) {
                    if let c = dfs(nxt, stack + [nxt]) { return c }
                }
            }
            visiting.remove(node)
            visited.insert(node)
            return nil
        }

        for key in graph.keys where !visited.contains(key) {
            if let c = dfs(key, [key]) { return c }
        }
        return nil
    }

    private func toggleRoute(_ id: String, enabled: Bool) async {
        guard var target = (model.config?.config.routes ?? []).first(where: { $0.id == id }) else { return }
        target.enabled = enabled
        if let err = await model.updateRoute(originalID: id, route: target) {
            model.errorMessage = err
        }
    }

    private func confirmDelete(_ id: String) async {
        deletingBusy = true
        let err = await model.deleteRoute(id: id)
        deletingBusy = false
        if let err {
            model.errorMessage = err
        }
        deletingRouteID = nil
    }

    private func updatePolicy(_ mutate: (inout DeviceConfig) -> Void) async {
        guard var cfg = model.config?.config else { return }
        mutate(&cfg)
        _ = await model.saveDeviceConfig(cfg)
    }
}

// MARK: - Lightweight Flow Layout (file-private)

private struct LapwingFlowLayout: Layout {
    var spacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxW = proposal.width ?? .infinity
        var x: CGFloat = 0
        var y: CGFloat = 0
        var rowH: CGFloat = 0
        for s in subviews {
            let sz = s.sizeThatFits(.unspecified)
            if x > 0 && x + sz.width > maxW {
                x = 0
                y += rowH + spacing
                rowH = 0
            }
            x += sz.width + spacing
            rowH = max(rowH, sz.height)
        }
        return CGSize(width: maxW == .infinity ? x : maxW, height: y + rowH)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowH: CGFloat = 0
        for s in subviews {
            let sz = s.sizeThatFits(.unspecified)
            if x > bounds.minX && x + sz.width > bounds.maxX {
                x = bounds.minX
                y += rowH + spacing
                rowH = 0
            }
            s.place(at: CGPoint(x: x, y: y + (rowH > 0 ? (rowH - sz.height) / 2 : 0)), proposal: ProposedViewSize(sz))
            x += sz.width + spacing
            rowH = max(rowH, sz.height)
        }
    }
}
