import LapwingClient
import SwiftUI

// MARK: - FrozenProvidersBanner (matching `web/src/components/FrozenProvidersBanner.tsx`)

struct FrozenProvidersBannerView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme
    var compact: Bool = false
    var onAddProvider: (() -> Void)? = nil
    @State private var expanded = false
    @State private var dismissedKey = ""

    private var frozen: [FrozenProviderStatus] { model.frozenProviders }
    private var activeCount: Int {
        let active = model.config?.config.activeProviders ?? []
        return active.isEmpty ? (model.config?.config.providers?.count ?? 0) : active.count
    }
    private var allActiveFrozen: Bool { activeCount > 0 && frozen.count >= activeCount }
    private var currentKey: String { frozen.map { "\($0.provider):\($0.untilUnixMS ?? 0)" }.sorted().joined(separator: ",") }

    var body: some View {
        if frozen.isEmpty || dismissedKey == currentKey {
            EmptyView()
        } else {
            let accent = allActiveFrozen ? LapwingTheme.rose : LapwingTheme.amber
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 10) {
                    Image(systemName: "snowflake")
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(accent, scheme))
                    if frozen.count == 1, let single = frozen.first {
                        ProviderGlyph(name: single.label ?? single.provider, type: single.provider, size: 18)
                        Text(allActiveFrozen ? "All active providers are temporarily paused" : (single.label ?? single.provider))
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        StatusPill(text: single.reason ?? "rate_limit", color: accent)
                        Label("\(LapwingTheme.formatDuration(single.remainingMS)) left", systemImage: "clock")
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    } else {
                        Text(allActiveFrozen ? "All active providers are temporarily paused" : "\(frozen.count) providers are temporarily paused")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        if let soonest = frozen.map(\.remainingMS).min() {
                            Label("\(LapwingTheme.formatDuration(soonest)) left", systemImage: "clock")
                                .font(.system(size: 11.5))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                    }
                    Spacer()
                    if frozen.count > 1 {
                        Button {
                            withAnimation(.easeInOut(duration: 0.15)) { expanded.toggle() }
                        } label: {
                            Label(expanded ? "Hide" : "Details", systemImage: expanded ? "chevron.up" : "chevron.down")
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    }
                    if activeCount <= 2, let onAddProvider {
                        Button { onAddProvider() } label: {
                            Label("Add free provider", systemImage: "plus")
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    }
                    Button(frozen.count == 1 ? "Unfreeze now" : "Unfreeze all") {
                        Task { await model.unfreeze(frozen.count == 1 ? frozen.first?.provider : nil) }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle(color: allActiveFrozen ? LapwingTheme.rose600 : LapwingTheme.amber600))

                    Button {
                        dismissedKey = currentKey
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 11, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .padding(4)
                    }
                    .buttonStyle(.plain)
                }

                if expanded && frozen.count > 1 {
                    Divider().background(LapwingTheme.tint200(accent, scheme))
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(frozen) { item in
                                HStack(spacing: 6) {
                                    ProviderGlyph(name: item.label ?? item.provider, type: item.provider, size: 16)
                                    Text(item.label ?? item.provider).font(.system(size: 11.5, weight: .semibold))
                                    StatusPill(text: item.reason ?? "rate_limit", color: LapwingTheme.amber)
                                    Text(LapwingTheme.formatDuration(item.remainingMS))
                                        .font(.system(size: 11, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    Button("Unfreeze") { Task { await model.unfreeze(item.provider) } }
                                        .buttonStyle(.plain)
                                        .font(.system(size: 11, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                                }
                                .padding(.horizontal, 9)
                                .padding(.vertical, 5)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                            }
                        }
                    }
                }
            }
            .padding(.horizontal, compact ? 12 : 14)
            .padding(.vertical, compact ? 8 : 10)
            .background(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(allActiveFrozen ? LapwingTheme.tint50(LapwingTheme.rose, scheme) : LapwingTheme.panel(scheme))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(allActiveFrozen ? LapwingTheme.tint200(LapwingTheme.rose, scheme) : LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 1)
            )
        }
    }
}

// MARK: - ModelScoreBadge (matching `web/src/components/ModelScoreBadge.tsx`)

struct ModelScoreBadgeView: View {
    @Environment(\.colorScheme) private var scheme
    let entry: ModelScoreEntry
    @State private var showPopover = false

    private var tierColor: Color {
        switch (entry.tier ?? "").uppercased() {
        case "S": return LapwingTheme.violet500
        case "A": return LapwingTheme.emerald
        case "B": return LapwingTheme.sky
        default: return LapwingTheme.mutedText(scheme)
        }
    }

    var body: some View {
        Button {
            showPopover.toggle()
        } label: {
            Text(entry.aaIntelligence.map { "AA \(Int($0.rounded()))" } ?? (entry.aaSpeed.map { "\(Int($0.rounded())) t/s" } ?? "—"))
                .font(.system(size: 10.5, weight: .bold, design: .monospaced))
                .foregroundStyle(LapwingTheme.labelColor(tierColor, scheme))
                .padding(.horizontal, 6)
                .padding(.vertical, 2.5)
                .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.tint50(tierColor, scheme)))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.tint200(tierColor, scheme), lineWidth: 0.75))
        }
        .buttonStyle(.plain)
        .popover(isPresented: $showPopover, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    VStack(alignment: .leading, spacing: 1) {
                        Text(entry.name ?? "Model").font(.system(size: 12.5, weight: .bold))
                        Text("Artificial Analysis v3").font(.system(size: 10)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    if entry.free == true { StatusPill(text: "Free", color: LapwingTheme.emerald) }
                    if let tier = entry.tier, !tier.isEmpty {
                        StatusPill(text: "Tier \(tier)", color: tierColor)
                    }
                }
                LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                    if let v = entry.aaIntelligence { metricTile("Intelligence", String(format: "%.1f / 100", v)) }
                    if let v = entry.aaCoding { metricTile("Coding", String(format: "%.1f", v)) }
                    else if let v = entry.aaEngineering { metricTile("Engineering", String(format: "%.1f", v)) }
                    if let v = entry.aaAgentic { metricTile("Agentic", String(format: "%.1f", v)) }
                    if let v = entry.aaSpeed { metricTile("Output Speed", String(format: "%.0f tok/s", v)) }
                    if let c = entry.context { metricTile("Context", LapwingTheme.formatContext(c)) }
                }
                if let cats = entry.categories, !cats.isEmpty {
                    HStack(spacing: 4) {
                        ForEach(cats.prefix(4), id: \.self) { cat in
                            Text(cat).font(.system(size: 10, weight: .medium))
                                .padding(.horizontal, 6).padding(.vertical, 2)
                                .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                        }
                    }
                }
            }
            .padding(12)
            .frame(width: 264)
            .background(LapwingTheme.panel(scheme))
        }
    }

    private func metricTile(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(.system(size: 10)).foregroundStyle(LapwingTheme.mutedText(scheme))
            Text(value).font(.system(size: 12, weight: .bold, design: .monospaced))
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(7)
        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
    }
}

// MARK: - ModelPickerModal (matching `web/src/components/ModelPickerModal.tsx`)

struct ModelPickerModalView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    var title: String = "Select Default Model"
    var subtitle: String = "Choose the model routed for this target."
    var currentModel: String
    var allowAuto: Bool = true
    var allowCustomModel: Bool = true
    var providerFilterOnly: [String]? = nil
    let onSelect: (String, String?) -> Void // (modelId, optional providerPin)
    let onClose: () -> Void

    @State private var search = ""
    @State private var providerChip = "all"
    @State private var expandProviders = false

    private var allModels: [ModelEntry] {
        model.models.filter { m in
            if let only = providerFilterOnly, !only.isEmpty {
                let pSet = Set(m.providers ?? [])
                if pSet.isDisjoint(with: only) { return false }
            }
            if providerChip != "all" {
                if !(m.providers ?? []).contains(providerChip) { return false }
            }
            let q = search.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if !q.isEmpty {
                return m.id.lowercased().contains(q)
                    || (m.providers ?? []).contains { $0.lowercased().contains(q) }
            }
            return true
        }
    }

    private var providerList: [String] {
        let base = providerFilterOnly ?? (model.config?.config.providers ?? []).map(\.name)
        return base.sorted()
    }

    var body: some View {
        CenteredModal(width: 660, onClose: onClose) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "sparkles").font(.system(size: 16)).foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(title).font(.system(size: 14, weight: .bold))
                        Text(subtitle).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { onClose() } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                VStack(spacing: 10) {
                    HStack(spacing: 6) {
                        Image(systemName: "magnifyingglass").foregroundStyle(LapwingTheme.mutedText(scheme))
                        TextField("Search model name…", text: $search)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12.5, design: .monospaced))
                        if !search.isEmpty {
                            Button { search = "" } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(LapwingTheme.mutedText(scheme)) }
                                .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 10).padding(.vertical, 7)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            chipBtn("all", "All")
                            ForEach(expandProviders ? providerList : Array(providerList.prefix(8)), id: \.self) { p in
                                chipBtn(p, p)
                            }
                            if providerList.count > 8 {
                                Button(expandProviders ? "Collapse" : "+\(providerList.count - 8)") {
                                    expandProviders.toggle()
                                }
                                .buttonStyle(.plain)
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(LapwingTheme.violetSoft)
                                .padding(.horizontal, 8).padding(.vertical, 4)
                            }
                        }
                    }
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    LazyVStack(spacing: 6) {
                        if allowAuto && providerChip == "all" && (search.isEmpty || "auto".contains(search.lowercased())) {
                            HStack(spacing: 10) {
                                Image(systemName: "sparkles").font(.system(size: 15)).foregroundStyle(LapwingTheme.violetSoft)
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text("auto").font(.system(size: 12.5, weight: .bold, design: .monospaced))
                                        StatusPill(text: "Auto Routing", color: LapwingTheme.violet500)
                                    }
                                    Text("Dynamically selects the best verified model by affinity, quota, and health.")
                                        .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                                Spacer()
                                if currentModel == "auto" {
                                    StatusPill(text: "✓ Default", color: LapwingTheme.violet500)
                                } else {
                                    Button("Select") { onSelect("auto", nil); onClose() }
                                        .buttonStyle(PrimaryVioletButtonStyle())
                                }
                            }
                            .padding(11)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 1))
                        }

                        let qTrim = search.trimmingCharacters(in: .whitespacesAndNewlines)
                        if allowCustomModel && !qTrim.isEmpty && !allModels.contains(where: { $0.id == qTrim }) {
                            HStack {
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text(qTrim).font(.system(size: 12.5, weight: .semibold, design: .monospaced))
                                        StatusPill(text: "Custom Model", color: LapwingTheme.amber)
                                    }
                                    Text("Use this exact model ID.").font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                                Spacer()
                                Button("Use Custom") { onSelect(qTrim, providerChip == "all" ? nil : providerChip); onClose() }
                                    .buttonStyle(SecondaryGhostButtonStyle())
                            }
                            .padding(10)
                            .background(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4])))
                        }

                        ForEach(allModels.prefix(80)) { m in
                            HStack(spacing: 10) {
                                if m.isRoute == true {
                                    Image(systemName: "arrow.triangle.branch").foregroundStyle(LapwingTheme.violetSoft).frame(width: 20)
                                } else {
                                    ProviderGlyph(name: m.providers?.first ?? "?", type: m.providers?.first, size: 20)
                                }
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text(m.id).font(.system(size: 12, weight: .semibold, design: .monospaced)).lineLimit(1)
                                        if m.isRoute == true { StatusPill(text: "Route", color: LapwingTheme.violet500) }
                                        if let ms = m.latencyMS, ms > 0 {
                                            Text(LapwingTheme.formatLatency(ms)).font(.system(size: 10, design: .monospaced)).foregroundStyle(LapwingTheme.emerald)
                                        }
                                    }
                                    Text((m.providers ?? []).prefix(3).joined(separator: ", "))
                                        .font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme)).lineLimit(1)
                                }
                                Spacer()
                                if currentModel == m.id {
                                    StatusPill(text: "✓ Selected", color: LapwingTheme.violet500)
                                } else {
                                    Button("Select") { onSelect(m.id, providerChip == "all" ? nil : providerChip); onClose() }
                                        .buttonStyle(SecondaryGhostButtonStyle())
                                }
                            }
                            .padding(.horizontal, 11).padding(.vertical, 8)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme).opacity(0.6)))
                        }
                    }
                    .padding(14)
                }
                .frame(height: 360)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Text("Current:").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    StatusPill(text: currentModel, color: LapwingTheme.violet500)
                    Spacer()
                    Button("Close") { onClose() }.buttonStyle(SecondaryGhostButtonStyle())
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func chipBtn(_ id: String, _ title: String) -> some View {
        let active = providerChip == id
        return Button(title) { providerChip = id }
            .buttonStyle(.plain)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .padding(.horizontal, 10).padding(.vertical, 4)
            .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
            .lineLimit(1)
            .fixedSize()
    }
}

// MARK: - Provider Preset Metadata (matching `Providers.tsx` 17 presets + Custom)

struct ProviderPreset: Identifiable {
    let id: String
    let label: String
    let protocolType: String
    let baseURL: String
    let defaultSlug: String
    let docsURL: String?

    static let all: [ProviderPreset] = [
        .init(id: "deepseek", label: "DeepSeek", protocolType: "openai_compatible", baseURL: "https://api.deepseek.com/v1", defaultSlug: "deepseek", docsURL: "https://platform.deepseek.com/api_keys"),
        .init(id: "anthropic", label: "Anthropic", protocolType: "anthropic", baseURL: "https://api.anthropic.com", defaultSlug: "anthropic", docsURL: "https://console.anthropic.com/settings/keys"),
        .init(id: "openai_chat", label: "OpenAI (Chat)", protocolType: "openai_chat", baseURL: "https://api.openai.com/v1", defaultSlug: "openai", docsURL: "https://platform.openai.com/api-keys"),
        .init(id: "openai_responses", label: "OpenAI (Responses)", protocolType: "openai_responses", baseURL: "https://api.openai.com/v1", defaultSlug: "openai-responses", docsURL: "https://platform.openai.com/api-keys"),
        .init(id: "openrouter", label: "OpenRouter", protocolType: "openai_compatible", baseURL: "https://openrouter.ai/api/v1", defaultSlug: "openrouter", docsURL: "https://openrouter.ai/keys"),
        .init(id: "groq", label: "Groq", protocolType: "openai_compatible", baseURL: "https://api.groq.com/openai/v1", defaultSlug: "groq", docsURL: "https://console.groq.com/keys"),
        .init(id: "mistral", label: "Mistral AI", protocolType: "openai_compatible", baseURL: "https://api.mistral.ai/v1", defaultSlug: "mistral", docsURL: "https://console.mistral.ai/api-keys"),
        .init(id: "opencode", label: "OpenCode Zen", protocolType: "openai_compatible", baseURL: "https://opencode.ai/zen/v1", defaultSlug: "opencode-zen", docsURL: nil),
        .init(id: "opencode_go", label: "OpenCode Go", protocolType: "openai_compatible", baseURL: "https://opencode.ai/zen/go/v1", defaultSlug: "opencode-go", docsURL: nil),
        .init(id: "aistudio", label: "AI Studio", protocolType: "google_ai_studio", baseURL: "https://generativelanguage.googleapis.com", defaultSlug: "aistudio", docsURL: "https://aistudio.google.com/apikey"),
        .init(id: "vertex", label: "Vertex AI", protocolType: "gcp_vertex_ai", baseURL: "https://us-central1-aiplatform.googleapis.com", defaultSlug: "vertex", docsURL: "https://console.cloud.google.com/vertex-ai"),
        .init(id: "nvidia", label: "NVIDIA NIM", protocolType: "openai_compatible", baseURL: "https://integrate.api.nvidia.com/v1", defaultSlug: "nvidia", docsURL: "https://build.nvidia.com"),
        .init(id: "cloudflare", label: "Cloudflare AI", protocolType: "openai_compatible", baseURL: "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1", defaultSlug: "cloudflare", docsURL: "https://dash.cloudflare.com"),
        .init(id: "fal", label: "fal.ai", protocolType: "fal", baseURL: "https://queue.fal.run", defaultSlug: "fal", docsURL: "https://fal.ai/dashboard/keys"),
        .init(id: "kie", label: "kie.ai", protocolType: "kie", baseURL: "https://api.kie.ai", defaultSlug: "kie", docsURL: "https://kie.ai"),
        .init(id: "replicate", label: "Replicate", protocolType: "replicate", baseURL: "https://api.replicate.com", defaultSlug: "replicate", docsURL: "https://replicate.com/account/api-tokens"),
        .init(id: "seeapi", label: "SeeAPI", protocolType: "seeapi", baseURL: "https://api.seeapi.com", defaultSlug: "seeapi", docsURL: nil),
        .init(id: "custom", label: "Custom", protocolType: "openai_compatible", baseURL: "", defaultSlug: "custom", docsURL: nil),
    ]
}

// MARK: - Model Context Editor Popover

func parseContextTokens(_ raw: String) -> Int? {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        .lowercased()
        .replacingOccurrences(of: ",", with: "")
        .replacingOccurrences(of: "_", with: "")
    guard !trimmed.isEmpty else { return 0 }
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
    return Int((v * multiplier).rounded())
}

struct ModelContextEditorPopover: View {
    let modelID: String
    let providers: [(id: String, name: String)]
    let initialContext: Int?
    let onSave: (String, Int?) async -> String?
    let onClose: () -> Void

    @Environment(\.colorScheme) private var scheme
    @State private var selectedProviderID: String
    @State private var inputText: String
    @State private var saving = false
    @State private var errorText: String? = nil

    private let presets: [(label: String, value: Int?)] = [
        ("Clear", nil),
        ("32K", 32_000),
        ("64K", 64_000),
        ("128K", 128_000),
        ("200K", 200_000),
        ("256K", 256_000),
        ("1M", 1_000_000),
    ]

    init(
        modelID: String,
        providers: [(id: String, name: String)],
        initialContext: Int?,
        onSave: @escaping (String, Int?) async -> String?,
        onClose: @escaping () -> Void
    ) {
        self.modelID = modelID
        self.providers = providers
        self.initialContext = initialContext
        self.onSave = onSave
        self.onClose = onClose
        _selectedProviderID = State(initialValue: providers.first?.id ?? "")
        _inputText = State(initialValue: (initialContext ?? 0) > 0 ? "\(initialContext!)" : "")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Edit Context Window")
                    .font(.system(size: 12, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(modelID)
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .lineLimit(1)
            }

            if providers.count > 1 {
                Picker("Provider", selection: $selectedProviderID) {
                    ForEach(providers, id: \.id) { p in
                        Text(p.name).tag(p.id)
                    }
                }
                .pickerStyle(.menu)
                .font(.system(size: 11.5))
            } else if let only = providers.first {
                Text(only.name)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(LapwingTheme.text700(scheme))
            }

            TextField("e.g. 128000, 128k, 1m", text: $inputText)
                .textFieldStyle(.plain)
                .font(.system(size: 12, design: .monospaced))
                .padding(.horizontal, 9)
                .padding(.vertical, 6)
                .background(
                    RoundedRectangle(cornerRadius: 7)
                        .fill(LapwingTheme.surface(scheme))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 7)
                        .strokeBorder(LapwingTheme.border(scheme), lineWidth: 1)
                )
                .onSubmit { save() }

            HStack(spacing: 4) {
                ForEach(presets, id: \.label) { p in
                    Button {
                        inputText = p.value.map(String.init) ?? ""
                        errorText = nil
                    } label: {
                        Text(p.label)
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 3)
                            .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.slate100(scheme)))
                    }
                    .buttonStyle(.plain)
                }
            }

            if let errorText, !errorText.isEmpty {
                Text(errorText)
                    .font(.system(size: 10.5))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
            }

            HStack(spacing: 8) {
                Button("Cancel") { onClose() }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(saving)
                Spacer()
                Button(saving ? "Saving…" : "Save") { save() }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(saving || selectedProviderID.isEmpty)
            }
        }
        .padding(12)
        .frame(width: 280)
        .background(LapwingTheme.panel(scheme))
    }

    private func save() {
        guard !saving else { return }
        guard let parsed = parseContextTokens(inputText) else {
            errorText = "Enter a number like 128000, 128k, or 1m."
            return
        }
        errorText = nil
        saving = true
        let targetProvider = selectedProviderID
        let ctxValue: Int? = parsed > 0 ? parsed : nil
        Task { @MainActor in
            let err = await onSave(targetProvider, ctxValue)
            saving = false
            if let err, !err.isEmpty {
                errorText = err
            } else {
                onClose()
            }
        }
    }
}
