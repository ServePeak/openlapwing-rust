import AppKit
import LapwingClient
import SwiftUI

struct ModelsView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    // Filters & sorting
    @State private var searchText = ""
    @State private var statusFilter: StatusFilter = .available
    @State private var selectedProvider: String = "all"
    @State private var selectedModality: ModalityFilter = .all
    @State private var selectedPrice: PriceFilter = .all
    @State private var selectedCategory: CategoryFilter = .all
    @State private var sortScore: SortDirection = .none
    @State private var sortLatency: SortDirection = .none

    // Pagination & catalog state
    @State private var displayLimit = 100
    @State private var currentPage = 0
    @State private var paginationMode: PaginationMode = .loadMore
    @State private var fullCatalog: [ModelEntry] = []
    @State private var catalogLoaded = false
    @State private var catalogLoading = false

    // UI popovers & expanders
    @State private var moreProvidersOpen = false
    @State private var providerPickerQuery = ""
    @State private var expandedRowIDs: Set<String> = []
    @State private var capabilityPopoverID: String? = nil
    @State private var pulsingAuto = false

    // MARK: - Types

    private enum StatusFilter: String, CaseIterable, Identifiable {
        case available, all, disabled
        var id: String { rawValue }
    }

    private enum ModalityFilter: String, CaseIterable, Identifiable {
        case all, chat, image, tts, transcribe, music, video
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .all: return "routes.filter_mod_all"
            case .chat: return "routes.filter_mod_chat"
            case .image: return "multimodal.tab_image"
            case .tts: return "models.cap_tts"
            case .transcribe: return "multimodal.sub_stt"
            case .music: return "models.cap_music"
            case .video: return "multimodal.tab_video"
            }
        }
        var label: String {
            switch self {
            case .all: return "All"
            case .chat: return "Chat"
            case .image: return "Image"
            case .tts: return "TTS"
            case .transcribe: return "STT"
            case .music: return "Music"
            case .video: return "Video"
            }
        }
    }

    private enum PriceFilter: String, CaseIterable, Identifiable {
        case all, free, paid
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .all: return "models.filter_price_all"
            case .free: return "models.filter_free"
            case .paid: return "models.filter_paid"
            }
        }
        var label: String {
            switch self {
            case .all: return "All prices"
            case .free: return "Free"
            case .paid: return "Paid"
            }
        }
    }

    private enum CategoryFilter: String, CaseIterable, Identifiable {
        case all, coding, agent, reasoning, vision, fast
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .all: return "models.tab_all"
            case .coding: return "models.score_cat_coding"
            case .agent: return "models.score_cat_agentic"
            case .reasoning: return "models.score_cat_reasoning"
            case .vision: return "models.score_cat_vision"
            case .fast: return "models.score_cat_fast"
            }
        }
        var label: String {
            switch self {
            case .all: return "All"
            case .coding: return "Coding"
            case .agent: return "Agent"
            case .reasoning: return "Reasoning"
            case .vision: return "Vision"
            case .fast: return "Fast"
            }
        }
    }

    private enum SortDirection {
        case none, asc, desc
    }

    private enum PaginationMode {
        case loadMore, paged
    }

    private struct EnrichedRow: Identifiable {
        let id: String
        let entry: ModelEntry
        let providers: [(id: String, name: String)]
        let available: Bool
        let latencyMS: Int?
        let contextWindow: Int?
        let inPrice: Double?
        let outPrice: Double?
        let isFree: Bool
        let isRoute: Bool
        let modality: ModalityFilter
        let capabilities: [String]
        let score: ModelScoreEntry?
        let categories: Set<String>
    }

    // MARK: - Derived Data

    private var defaultModel: String {
        let dm = (model.config?.config.defaultModel ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return dm.isEmpty ? "auto" : dm
    }

    private var providerRecords: [ProviderRecord] {
        model.config?.config.providers ?? []
    }

    private var providerMap: [String: ProviderRecord] {
        var map: [String: ProviderRecord] = [:]
        for p in providerRecords {
            map[p.name] = p
        }
        return map
    }

    private var activeProviderSet: Set<String> {
        guard let cfg = model.config?.config else { return [] }
        if let active = cfg.activeProviders {
            return Set(active.map { $0.lowercased() })
        }
        return Set(providerRecords.map { $0.name.lowercased() })
    }

    private func displayName(for providerID: String) -> String {
        let trimmed = providerID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return providerID }
        let rec = providerMap[trimmed] ?? providerRecords.first(where: { $0.name.lowercased() == trimmed.lowercased() })
        let label = (rec?.label ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if label.isEmpty || trimmed.lowercased().contains(label.lowercased()) {
            return trimmed
        }
        return "\(trimmed) · \(label)"
    }

    private func shortDisplayName(for providerID: String) -> String {
        displayName(for: providerID)
    }

    private var sourceEntries: [ModelEntry] {
        let raw = catalogLoaded && !fullCatalog.isEmpty ? fullCatalog : model.models
        return raw.filter { $0.isAuto != true && $0.id != "auto" }
    }

    private var autoEntry: ModelEntry? {
        let raw = catalogLoaded && !fullCatalog.isEmpty ? fullCatalog : model.models
        return raw.first(where: { $0.isAuto == true || $0.id == "auto" })
    }

    private func inferModality(_ entry: ModelEntry) -> ModalityFilter {
        let serverMod = (entry.modality ?? "").lowercased()
        switch serverMod {
        case "image": return .image
        case "audio_tts", "tts": return .tts
        case "audio_stt", "stt", "transcribe": return .transcribe
        case "music": return .music
        case "video": return .video
        case "chat": return .chat
        default: break
        }
        if entry.isRoute == true { return .chat }
        let id = entry.id.lowercased()
        if id.contains("whisper") || id.contains("transcribe") || id.contains("asr") || id.contains("stt") {
            return .transcribe
        }
        if id.contains("tts") || id.contains("speech") || id.contains("eleven") || id.contains("kokoro") {
            return .tts
        }
        if id.contains("music") || id.contains("suno") || id.contains("udio") || id.contains("lyria") {
            return .music
        }
        if id.contains("sora") || id.contains("veo") || id.contains("kling") || id.contains("runway") || id.contains("video") || id.contains("pika") {
            return .video
        }
        if id.contains("dall-e") || id.contains("flux") || id.contains("imagen") || id.contains("midjourney") || id.contains("stable-diffusion") || id.contains("ideogram") || id.contains("image") {
            return .image
        }
        return .chat
    }

    private func inferCapabilities(_ entry: ModelEntry, modality: ModalityFilter) -> [String] {
        switch modality {
        case .transcribe: return ["Audio In"]
        case .tts: return ["TTS"]
        case .music: return ["Music"]
        case .video: return ["Video"]
        case .image: return ["Image"]
        default:
            let lower = entry.id.lowercased()
            var caps = ["Chat"]
            if lower.contains("code") || lower.contains("codex") || lower.contains("devstral") || lower.contains("starcoder") {
                caps.append("Code")
            }
            if lower.contains("reason") || lower.contains("r1") || lower.contains("o1") || lower.contains("o3") || lower.contains("o4") || lower.contains("thinking") {
                caps.append("Reasoning")
            }
            if lower.contains("vision") || lower.contains("-vl") || lower.contains("multimodal") || lower.contains("4o") || lower.contains("gemini") {
                caps.append("Vision")
            }
            if lower.contains("embed") {
                return ["Embedding"]
            }
            return caps
        }
    }

    private func scoreFor(_ id: String) -> ModelScoreEntry? {
        if let exact = model.modelScores[id] { return exact }
        let lower = id.lowercased()
        if let exact = model.modelScores[lower] { return exact }
        if let last = lower.split(separator: "/").last.map(String.init),
           let s = model.modelScores[last] {
            return s
        }
        return nil
    }

    private func isExplicitFreeID(_ id: String) -> Bool {
        let lower = id.lowercased()
        return lower.hasSuffix(":free") || lower.contains("/free") || lower.hasSuffix("-free")
    }

    private func buildRow(_ entry: ModelEntry) -> EnrichedRow {
        let modality = inferModality(entry)
        let caps = inferCapabilities(entry, modality: modality)
        let provIDs = (entry.providers?.isEmpty == false ? entry.providers! : [entry.ownedBy ?? "custom"])
        let provPairs = provIDs.map { (id: $0, name: displayName(for: $0)) }
        let isAvail = entry.available != false
        let score = scoreFor(entry.id)

        var bestLatency: Int? = (entry.latencyMS ?? 0) > 0 ? entry.latencyMS : nil
        var bestContext: Int? = entry.contextLength ?? entry.contextWindow ?? entry.maxInputTokens ?? score?.context
        var bestIn: Double? = entry.inputPricePer1M
        var bestOut: Double? = entry.outputPricePer1M
        var freeFlag = entry.free == true || isExplicitFreeID(entry.id) || score?.free == true

        for pid in provIDs {
            guard let rec = providerMap[pid] else { continue }
            if let st = rec.modelStatus?[entry.id], st.available, let ms = st.latencyMS, ms > 0 {
                if bestLatency == nil || ms < bestLatency! { bestLatency = ms }
            }
            if let c = rec.modelContext?[entry.id], c > 0 {
                if bestContext == nil || c > bestContext! { bestContext = c }
            }
            if let pr = rec.modelPricing?[entry.id], let inp = pr.inputPer1M, let outp = pr.outputPer1M {
                if bestIn == nil || inp < bestIn! {
                    bestIn = inp
                    bestOut = outp
                }
            }
            if rec.modelFree?[entry.id] == true || rec.free == true {
                freeFlag = true
            }
        }
        if let inp = bestIn, let outp = bestOut, inp == 0 && outp == 0 {
            freeFlag = true
        }

        var cats: Set<String> = Set((score?.categories ?? []).map { $0.lowercased() })
        let lower = entry.id.lowercased()
        if caps.contains("Code") || (score?.aaCoding ?? 0) >= 55 || (score?.aaEngineering ?? 0) >= 55 {
            cats.insert("coding")
        }
        if (score?.aaAgentic ?? 0) >= 55 || lower.contains("agent") {
            cats.insert("agent")
        }
        if caps.contains("Reasoning") || lower.contains("r1") || lower.contains("think") {
            cats.insert("reasoning")
        }
        if caps.contains("Vision") {
            cats.insert("vision")
        }
        if (score?.aaSpeed ?? 0) >= 90 || lower.contains("flash") || lower.contains("mini") || lower.contains("haiku") || lower.contains("fast") || (bestLatency != nil && bestLatency! < 800) {
            cats.insert("fast")
        }

        return EnrichedRow(
            id: entry.id,
            entry: entry,
            providers: provPairs,
            available: isAvail,
            latencyMS: bestLatency,
            contextWindow: bestContext,
            inPrice: bestIn,
            outPrice: bestOut,
            isFree: freeFlag,
            isRoute: entry.isRoute == true,
            modality: modality,
            capabilities: caps,
            score: score,
            categories: cats
        )
    }

    private var allRows: [EnrichedRow] {
        sourceEntries.map(buildRow)
    }

    private var statusCounts: (available: Int, all: Int, disabled: Int) {
        let rows = allRows
        let avail = rows.filter(\.available).count
        let disabled = rows.count - avail
        let autoBonus = autoEntry != nil ? 1 : 0
        let autoAvail = (autoEntry?.available != false && autoEntry != nil) ? 1 : 0
        return (
            available: avail + autoAvail,
            all: rows.count + autoBonus,
            disabled: disabled + (autoBonus - autoAvail)
        )
    }

    private var rowsAfterStatusAndSearch: [EnrichedRow] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return allRows.filter { row in
            switch statusFilter {
            case .available: if !row.available { return false }
            case .disabled: if row.available { return false }
            case .all: break
            }
            if !q.isEmpty {
                let idMatch = row.id.lowercased().contains(q)
                let provMatch = row.providers.contains { $0.id.lowercased().contains(q) || $0.name.lowercased().contains(q) }
                if !idMatch && !provMatch { return false }
            }
            return true
        }
    }

    private var providerCounts: [(id: String, name: String, count: Int, active: Bool)] {
        var counts: [String: Int] = [:]
        for row in rowsAfterStatusAndSearch {
            for p in row.providers {
                counts[p.id, default: 0] += 1
            }
        }
        var items: [(id: String, name: String, count: Int, active: Bool)] = []
        var seen: Set<String> = []
        for p in providerRecords {
            seen.insert(p.name)
            items.append((
                id: p.name,
                name: displayName(for: p.name),
                count: counts[p.name] ?? 0,
                active: activeProviderSet.contains(p.name.lowercased())
            ))
        }
        for (pid, cnt) in counts where !seen.contains(pid) {
            items.append((id: pid, name: displayName(for: pid), count: cnt, active: true))
        }
        return items.sorted {
            if $0.active != $1.active { return $0.active && !$1.active }
            if $0.count != $1.count { return $0.count > $1.count }
            return $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending
        }
    }

    private var rowsAfterProvider: [EnrichedRow] {
        guard selectedProvider != "all" else { return rowsAfterStatusAndSearch }
        return rowsAfterStatusAndSearch.filter { row in
            row.providers.contains { $0.id.lowercased() == selectedProvider.lowercased() }
        }
    }

    private var modalityCounts: [ModalityFilter: Int] {
        var map: [ModalityFilter: Int] = [.all: rowsAfterProvider.count]
        for r in rowsAfterProvider {
            map[r.modality, default: 0] += 1
        }
        return map
    }

    private var rowsAfterModality: [EnrichedRow] {
        guard selectedModality != .all else { return rowsAfterProvider }
        return rowsAfterProvider.filter { $0.modality == selectedModality }
    }

    private var priceCounts: (all: Int, free: Int, paid: Int) {
        let base = rowsAfterModality
        let free = base.filter(\.isFree).count
        return (all: base.count, free: free, paid: base.count - free)
    }

    private var showPinnedAuto: Bool {
        guard selectedProvider == "all",
              selectedModality == .all || selectedModality == .chat,
              selectedPrice == .all,
              selectedCategory == .all else { return false }
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if !q.isEmpty && !"auto".contains(q) && !"smart".contains(q) { return false }
        let autoAvail = autoEntry?.available != false
        switch statusFilter {
        case .available: return autoAvail
        case .disabled: return !autoAvail
        case .all: return true
        }
    }

    private var filteredAndSortedRows: [EnrichedRow] {
        var list = rowsAfterModality.filter { row in
            switch selectedPrice {
            case .free: if !row.isFree { return false }
            case .paid: if row.isFree { return false }
            case .all: break
            }
            if selectedCategory != .all {
                if !row.categories.contains(selectedCategory.rawValue) { return false }
            }
            return true
        }

        if sortScore != .none {
            list.sort { a, b in
                let av = a.score?.aaIntelligence ?? -1
                let bv = b.score?.aaIntelligence ?? -1
                if av != bv {
                    if av < 0 { return false }
                    if bv < 0 { return true }
                    return sortScore == .desc ? av > bv : av < bv
                }
                return a.id.localizedCaseInsensitiveCompare(b.id) == .orderedAscending
            }
        } else if sortLatency != .none {
            list.sort { a, b in
                let av = a.latencyMS ?? Int.max
                let bv = b.latencyMS ?? Int.max
                if av != bv {
                    return sortLatency == .asc ? av < bv : av > bv
                }
                return a.id.localizedCaseInsensitiveCompare(b.id) == .orderedAscending
            }
        }
        return list
    }

    private var displayedRows: [EnrichedRow] {
        let all = filteredAndSortedRows
        switch paginationMode {
        case .loadMore:
            return Array(all.prefix(displayLimit))
        case .paged:
            let start = currentPage * 100
            guard start < all.count else { return [] }
            return Array(all[start..<min(start + 100, all.count)])
        }
    }

    private var totalPages: Int {
        max(1, Int(ceil(Double(filteredAndSortedRows.count) / 100.0)))
    }

    // MARK: - Body

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            headerBar
            filterCard
            modalityAndPriceRow
            tableCard
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            paginationFooter
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onAppear {
            withAnimation(.easeInOut(duration: 1.4).repeatForever(autoreverses: true)) {
                pulsingAuto = true
            }
            Task { await loadFullCatalog() }
        }
        .onChange(of: searchText) { _, _ in
            currentPage = 0
            displayLimit = 100
            paginationMode = .loadMore
        }
        .onChange(of: model.models.count) { _, _ in
            if !catalogLoaded {
                Task { await loadFullCatalog() }
            }
        }
    }

    // MARK: - Header

    private var headerBar: some View {
        HStack(alignment: .center, spacing: 16) {
            VStack(alignment: .leading, spacing: 4) {
                Text(model.t("models.title", fallback: "Models Directory"))
                    .font(.system(size: 24, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("models.subtitle", fallback: "Unified models catalog (does not override agent-specific models)"))
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            Spacer(minLength: 12)
            HStack(spacing: 10) {
                // Read-only Default Model pill
                HStack(spacing: 6) {
                    Text("\(model.t("models.lbl_current_default", fallback: "Default Model")):")
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    Text(defaultModel == "auto" ? model.t("models.lbl_auto_mode", fallback: "Smart Auto Pick (auto)") : defaultModel)
                        .font(.system(size: 11.5, weight: .semibold, design: defaultModel == "auto" ? .default : .monospaced))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                        .lineLimit(1)
                    if defaultModel == "auto" {
                        Circle()
                            .fill(LapwingTheme.violet500)
                            .frame(width: 6, height: 6)
                            .scaleEffect(pulsingAuto ? 1.18 : 0.86)
                            .opacity(pulsingAuto ? 1.0 : 0.55)
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(LapwingTheme.panel(scheme))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(LapwingTheme.border(scheme), lineWidth: 1)
                )

                // Search box
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                    TextField(model.t("models.search_placeholder", fallback: "Search model name..."), text: $searchText)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12))
                    if !searchText.isEmpty {
                        Button {
                            searchText = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.system(size: 12))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 11)
                .padding(.vertical, 7)
                .frame(width: 224)
                .background(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(LapwingTheme.panel(scheme))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(LapwingTheme.border(scheme), lineWidth: 1)
                )
            }
        }
    }

    // MARK: - Sticky Filter Card

    private var filterCard: some View {
        let counts = statusCounts
        let provs = providerCounts
        let topFour = Array(provs.prefix(4))
        let overflowCount = max(0, provs.count - topFour.count)
        let selectedInOverflow = selectedProvider != "all" && !topFour.contains(where: { $0.id == selectedProvider })

        return LapwingCard(padding: 12, cornerRadius: 14) {
            VStack(alignment: .leading, spacing: 10) {
                // Row 1: Availability segmented tabs
                HStack(spacing: 4) {
                    statusSegment(.available, model.t("models.tab_available", fallback: "Available"), counts.available, LapwingTheme.emerald)
                    statusSegment(.all, model.t("models.tab_all", fallback: "All"), counts.all, nil)
                    statusSegment(.disabled, model.t("models.tab_disabled", fallback: "Disabled"), counts.disabled, LapwingTheme.rose)
                    Spacer()
                    if catalogLoading {
                        ProgressView()
                            .controlSize(.small)
                            .padding(.trailing, 4)
                    }
                }
                .padding(3)
                .background(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(LapwingTheme.surface(scheme))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75)
                )

                // Provider chips row
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 7) {
                        providerChip(id: "all", label: model.t("models.tab_all_providers", fallback: "All Providers"), count: rowsAfterStatusAndSearch.count, isAll: true)
                        ForEach(topFour, id: \.id) { p in
                            providerChip(id: p.id, label: p.name, count: p.count, isAll: false)
                        }
                        if selectedInOverflow, let match = provs.first(where: { $0.id == selectedProvider }) {
                            providerChip(id: match.id, label: match.name, count: match.count, isAll: false)
                        }
                        if overflowCount > 0 {
                            Button {
                                moreProvidersOpen.toggle()
                            } label: {
                                HStack(spacing: 4) {
                                    Text("\(model.t("models.more_providers", fallback: "More")) (+\(overflowCount))")
                                        .font(.system(size: 11.5, weight: .semibold))
                                    Image(systemName: "chevron.down")
                                        .font(.system(size: 9.5, weight: .bold))
                                }
                                .foregroundStyle(LapwingTheme.text700(scheme))
                                .padding(.horizontal, 11)
                                .padding(.vertical, 5)
                                .background(Capsule().fill(LapwingTheme.surface(scheme)))
                                .overlay(Capsule().strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            }
                            .buttonStyle(.plain)
                            .popover(isPresented: $moreProvidersOpen, arrowEdge: .bottom) {
                                moreProvidersPopover(provs)
                            }
                        }
                    }
                }
            }
        }
    }

    private func statusSegment(_ filter: StatusFilter, _ title: String, _ count: Int, _ dotColor: Color?) -> some View {
        let active = statusFilter == filter
        return Button {
            statusFilter = filter
            currentPage = 0
            displayLimit = 100
        } label: {
            HStack(spacing: 5) {
                if let dotColor {
                    Circle().fill(dotColor).frame(width: 6, height: 6)
                }
                Text("\(title) (\(count))")
                    .font(.system(size: 11.5, weight: active ? .semibold : .medium))
                    .monospacedDigit()
            }
            .foregroundStyle(
                active
                    ? (dotColor.map { LapwingTheme.labelColor($0, scheme) } ?? LapwingTheme.text900(scheme))
                    : LapwingTheme.mutedText(scheme)
            )
            .padding(.horizontal, 11)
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

    private func providerChip(id: String, label: String, count: Int, isAll: Bool) -> some View {
        let active = selectedProvider == id
        return Button {
            selectedProvider = id
            currentPage = 0
            displayLimit = 100
        } label: {
            HStack(spacing: 6) {
                if !isAll {
                    ProviderGlyph(name: label, type: id, size: 15)
                }
                Text(label)
                    .font(.system(size: 11.5, weight: .semibold))
                    .lineLimit(1)
                    .frame(maxWidth: isAll ? nil : 150, alignment: .leading)
                Text("\(count)")
                    .font(.system(size: 10, weight: .bold, design: .monospaced))
                    .padding(.horizontal, 5.5)
                    .padding(.vertical, 1.5)
                    .background(
                        Capsule().fill(active ? Color.white.opacity(0.22) : LapwingTheme.slate100(scheme))
                    )
            }
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .padding(.horizontal, isAll ? 12 : 9)
            .padding(.vertical, 5)
            .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
            .overlay(Capsule().strokeBorder(active ? Color.clear : LapwingTheme.border(scheme), lineWidth: 0.9))
        }
        .buttonStyle(.plain)
        .fixedSize(horizontal: true, vertical: false)
    }

    private func moreProvidersPopover(_ provs: [(id: String, name: String, count: Int, active: Bool)]) -> some View {
        let q = providerPickerQuery.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let filtered = provs.filter { q.isEmpty || $0.id.lowercased().contains(q) || $0.name.lowercased().contains(q) }
        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                TextField(model.t("models.search_provider_placeholder", fallback: "Filter providers..."), text: $providerPickerQuery)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                if !providerPickerQuery.isEmpty {
                    Button { providerPickerQuery = "" } label: {
                        Image(systemName: "xmark.circle.fill").foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))

            ScrollView {
                LazyVStack(spacing: 3) {
                    ForEach(filtered, id: \.id) { p in
                        let active = selectedProvider == p.id
                        Button {
                            selectedProvider = p.id
                            moreProvidersOpen = false
                            currentPage = 0
                            displayLimit = 100
                        } label: {
                            HStack(spacing: 8) {
                                ProviderGlyph(name: p.name, type: p.id, size: 17)
                                Text(p.name)
                                    .font(.system(size: 12, weight: active ? .semibold : .medium))
                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                    .lineLimit(1)
                                Spacer()
                                if !p.active {
                                    Text("Off")
                                        .font(.system(size: 9.5, weight: .semibold))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                                Text("\(p.count)")
                                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                if active {
                                    Image(systemName: "checkmark")
                                        .font(.system(size: 10.5, weight: .bold))
                                        .foregroundStyle(LapwingTheme.violet500)
                                }
                            }
                            .padding(.horizontal, 8)
                            .padding(.vertical, 6)
                            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : Color.clear))
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .frame(maxHeight: 280)
        }
        .padding(10)
        .frame(width: 280)
        .background(LapwingTheme.panel(scheme))
    }

    // MARK: - Filter Row 2 (Modality | Price | AA Category)

    private var modalityAndPriceRow: some View {
        let modCounts = modalityCounts
        let pCounts = priceCounts
        let visibleModalities = ModalityFilter.allCases.filter { mod in
            mod == .all || mod == .chat || (modCounts[mod] ?? 0) > 0 || selectedModality == mod
        }

        return ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(visibleModalities) { mod in
                    let active = selectedModality == mod
                    pillFilterButton(
                        title: model.t(mod.localizedKey, fallback: mod.label),
                        count: modCounts[mod] ?? 0,
                        active: active,
                        activeColor: LapwingTheme.violet
                    ) {
                        selectedModality = mod
                        currentPage = 0
                        displayLimit = 100
                    }
                }

                Rectangle()
                    .fill(LapwingTheme.border(scheme))
                    .frame(width: 1, height: 18)
                    .padding(.horizontal, 2)

                ForEach(PriceFilter.allCases) { p in
                    let active = selectedPrice == p
                    let cnt = p == .all ? pCounts.all : (p == .free ? pCounts.free : pCounts.paid)
                    pillFilterButton(
                        title: model.t(p.localizedKey, fallback: p.label),
                        count: cnt,
                        active: active,
                        activeColor: p == .paid ? LapwingTheme.amber600 : LapwingTheme.emerald
                    ) {
                        selectedPrice = p
                        currentPage = 0
                        displayLimit = 100
                    }
                }

                Rectangle()
                    .fill(LapwingTheme.border(scheme))
                    .frame(width: 1, height: 18)
                    .padding(.horizontal, 2)

                ForEach(CategoryFilter.allCases.filter { $0 != .all }) { cat in
                    let active = selectedCategory == cat
                    Button {
                        selectedCategory = active ? .all : cat
                        currentPage = 0
                        displayLimit = 100
                    } label: {
                        Text(model.t(cat.localizedKey, fallback: cat.label))
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(active ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.mutedText(scheme))
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .background(Capsule().fill(active ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : LapwingTheme.panel(scheme)))
                            .overlay(Capsule().strokeBorder(active ? LapwingTheme.tint200(LapwingTheme.violet500, scheme) : LapwingTheme.border(scheme), lineWidth: 0.9))
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.vertical, 1)
        }
    }

    private func pillFilterButton(title: String, count: Int, active: Bool, activeColor: Color, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 5) {
                Text(title)
                    .font(.system(size: 11.5, weight: .semibold))
                Text("\(count)")
                    .font(.system(size: 10, weight: .bold, design: .monospaced))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(Capsule().fill(active ? Color.white.opacity(0.24) : LapwingTheme.slate100(scheme)))
            }
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Capsule().fill(active ? activeColor : LapwingTheme.panel(scheme)))
            .overlay(Capsule().strokeBorder(active ? Color.clear : LapwingTheme.border(scheme), lineWidth: 0.9))
        }
        .buttonStyle(.plain)
        .fixedSize(horizontal: true, vertical: false)
    }

    // MARK: - 9-Column Table

    private var tableCard: some View {
        LapwingCard(padding: 0, cornerRadius: 14) {
            GeometryReader { geo in
                let tableWidth = max(geo.size.width, 980)
                ScrollView(.horizontal, showsIndicators: geo.size.width < 980) {
                    VStack(spacing: 0) {
                        tableHeader
                        Divider().background(LapwingTheme.border(scheme))

                        if displayedRows.isEmpty && !showPinnedAuto {
                            VStack(spacing: 8) {
                                Image(systemName: "shippingbox")
                                    .font(.system(size: 26))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme).opacity(0.6))
                                Text(model.t("playground.no_matching_models", fallback: "No matching models."))
                                    .font(.system(size: 13, weight: .medium))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .frame(maxWidth: .infinity, minHeight: 220)
                        } else {
                            ScrollView(.vertical) {
                                LazyVStack(spacing: 0) {
                                    if showPinnedAuto {
                                        pinnedAutoRow
                                        Divider().background(LapwingTheme.tint200(LapwingTheme.violet500, scheme))
                                    }
                                    ForEach(displayedRows) { row in
                                        modelRow(row)
                                        if expandedRowIDs.contains(row.id) {
                                            expandedProvidersDrawer(row)
                                        }
                                        Divider().background(LapwingTheme.border(scheme).opacity(0.42))
                                    }
                                }
                            }
                        }
                    }
                    .frame(width: tableWidth, alignment: .leading)
                }
            }
        }
    }

    private var tableHeader: some View {
        HStack(spacing: 8) {
            Text(model.t("models.th_model_name", fallback: "Model Name"))
                .lineLimit(1)
                .frame(minWidth: 210, maxWidth: .infinity, alignment: .leading)

            sortableHeader(model.t("models.th_aa_score", fallback: "AA Score"), active: sortScore != .none, dir: sortScore, width: 72, alignment: .leading) {
                sortLatency = .none
                sortScore = sortScore == .desc ? .asc : (sortScore == .asc ? .none : .desc)
            }

            sortableHeader(model.t("models.th_latency", fallback: "Latency"), active: sortLatency != .none, dir: sortLatency, width: 66, alignment: .leading) {
                sortScore = .none
                sortLatency = sortLatency == .asc ? .desc : (sortLatency == .desc ? .none : .asc)
            }

            Text(model.t("models.th_source_provider", fallback: "Source Provider"))
                .lineLimit(1)
                .frame(width: 148, alignment: .leading)

            Text(model.t("models.th_price", fallback: "Price / 1M"))
                .lineLimit(1)
                .frame(width: 88, alignment: .leading)

            Text(model.t("models.th_context", fallback: "Context"))
                .lineLimit(1)
                .frame(width: 56, alignment: .leading)

            Text(model.t("models.th_capability", fallback: "Capability"))
                .lineLimit(1)
                .frame(width: 82, alignment: .leading)

            Text(model.t("models.th_status", fallback: "Status"))
                .lineLimit(1)
                .frame(width: 80, alignment: .leading)

            Text(model.t("models.th_actions", fallback: "Actions"))
                .lineLimit(1)
                .frame(width: 152, alignment: .trailing)
        }
        .font(.system(size: 11, weight: .semibold))
        .foregroundStyle(LapwingTheme.mutedText(scheme))
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(LapwingTheme.surface(scheme).opacity(0.72))
    }

    private func sortableHeader(_ title: String, active: Bool, dir: SortDirection, width: CGFloat, alignment: Alignment, onTap: @escaping () -> Void) -> some View {
        Button(action: onTap) {
            HStack(spacing: 3) {
                Text(title).lineLimit(1)
                Image(systemName: dir == .asc ? "arrow.up" : (dir == .desc ? "arrow.down" : "arrow.up.arrow.down"))
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(active ? LapwingTheme.violet500 : LapwingTheme.mutedText(scheme).opacity(0.7))
            }
            .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.mutedText(scheme))
            .frame(width: width, alignment: alignment)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private var pinnedAutoRow: some View {
        let isDef = defaultModel == "auto"
        let avail = autoEntry?.available != false

        return HStack(spacing: 8) {
            HStack(spacing: 7) {
                Image(systemName: "sparkles")
                    .font(.system(size: 13))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                Text("auto")
                    .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                    .lineLimit(1)
                if isDef {
                    StatusPill(text: model.t("models.badge_default", fallback: "Default"), color: LapwingTheme.violet500, dot: true)
                }
            }
            .frame(minWidth: 210, maxWidth: .infinity, alignment: .leading)

            Text("-").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                .frame(width: 72, alignment: .leading)
            Text("-").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                .frame(width: 66, alignment: .leading)

            Text(model.t("models.auto_row_desc", fallback: "Gateway automatically picks from verified available models by health and latency"))
                .font(.system(size: 11.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(1)
                .frame(width: 148 + 8 + 88 + 8 + 56 + 8 + 82, alignment: .leading)

            HStack(spacing: 5) {
                Circle().fill(avail ? LapwingTheme.emerald : LapwingTheme.rose).frame(width: 6, height: 6)
                Text(avail ? model.t("models.status_available", fallback: "Available") : model.t("models.status_offline", fallback: "Disabled"))
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(LapwingTheme.labelColor(avail ? LapwingTheme.emerald : LapwingTheme.rose, scheme))
                    .lineLimit(1)
            }
            .frame(width: 80, alignment: .leading)

            rowActions(modelID: "auto", firstProvider: nil, modality: .chat, isDefault: isDef)
                .frame(width: 152, alignment: .trailing)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(LapwingTheme.tint50(LapwingTheme.violet500, scheme))
    }

    private func modelRow(_ row: EnrichedRow) -> some View {
        let isDef = defaultModel == row.id
        let firstProv = row.providers.first
        let extraProvCount = max(0, row.providers.count - 1)
        let isExpanded = expandedRowIDs.contains(row.id)
        let primaryCap = row.capabilities.first ?? "Chat"
        let extraCaps = max(0, row.capabilities.count - 1)

        return HStack(spacing: 8) {
            // Model Name (generous width, never wraps vertically)
            HStack(spacing: 6) {
                Text(row.id)
                    .font(.system(size: 12.5, weight: .semibold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .textSelection(.enabled)
                if isDef {
                    StatusPill(text: model.t("models.badge_default", fallback: "Default"), color: LapwingTheme.violet500)
                }
                if row.isRoute {
                    StatusPill(text: model.t("routes.badge_route", fallback: "Route"), color: LapwingTheme.sky)
                }
                if row.isFree {
                    StatusPill(text: model.t("models.score_free_badge", fallback: "Free"), color: LapwingTheme.emerald)
                }
            }
            .frame(minWidth: 210, maxWidth: .infinity, alignment: .leading)

            // AA Score
            Group {
                if let score = row.score, (score.aaIntelligence != nil || score.aaSpeed != nil) {
                    ModelScoreBadgeView(entry: score)
                } else {
                    Text("-")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
            }
            .frame(width: 72, alignment: .leading)

            // Latency
            Text(row.latencyMS.map { LapwingTheme.formatLatency($0) } ?? "-")
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(latencyColor(row.latencyMS))
                .lineLimit(1)
                .frame(width: 66, alignment: .leading)

            // Source Provider + inline expander
            HStack(spacing: 5) {
                if let fp = firstProv {
                    HStack(spacing: 5) {
                        ProviderGlyph(name: fp.name, type: fp.id, size: 16)
                        Text(shortDisplayName(for: fp.id))
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3.5)
                    .background(Capsule().fill(LapwingTheme.surface(scheme)))
                    .overlay(Capsule().strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))

                    if extraProvCount > 0 {
                        Button {
                            withAnimation(.easeInOut(duration: 0.16)) {
                                if isExpanded { expandedRowIDs.remove(row.id) }
                                else { expandedRowIDs.insert(row.id) }
                            }
                        } label: {
                            Text(isExpanded ? "−\(extraProvCount)" : "+\(extraProvCount)")
                                .font(.system(size: 10, weight: .bold, design: .monospaced))
                                .foregroundStyle(isExpanded ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.text700(scheme))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 3)
                                .background(Capsule().fill(isExpanded ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : LapwingTheme.slate100(scheme)))
                        }
                        .buttonStyle(.plain)
                        .fixedSize()
                    }
                } else {
                    Text("-").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                }
            }
            .frame(width: 148, alignment: .leading)

            // Price / 1M
            Group {
                if row.isFree {
                    Text(model.t("models.score_free_badge", fallback: "Free"))
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                } else if let inp = row.inPrice, let outp = row.outPrice {
                    Text(String(format: "$%.2f/$%.2f", inp, outp))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .lineLimit(1)
                } else {
                    Text("-")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
            }
            .frame(width: 88, alignment: .leading)

            // Context
            Text(row.contextWindow.map { LapwingTheme.formatContext($0) } ?? "-")
                .font(.system(size: 11.5, design: .monospaced))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(1)
                .frame(width: 56, alignment: .leading)

            // Capability w/ +N popover
            HStack(spacing: 4) {
                Text(primaryCap)
                    .font(.system(size: 10.5, weight: .medium))
                    .foregroundStyle(LapwingTheme.text700(scheme))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                    .lineLimit(1)

                if extraCaps > 0 {
                    Button {
                        capabilityPopoverID = capabilityPopoverID == row.id ? nil : row.id
                    } label: {
                        Text("+\(extraCaps)")
                            .font(.system(size: 9.5, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .padding(.horizontal, 4.5)
                            .padding(.vertical, 2.5)
                            .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.slate100(scheme)))
                    }
                    .buttonStyle(.plain)
                    .popover(isPresented: Binding(
                        get: { capabilityPopoverID == row.id },
                        set: { if !$0 { capabilityPopoverID = nil } }
                    ), arrowEdge: .bottom) {
                        VStack(alignment: .leading, spacing: 6) {
                            Text(model.t("models.th_capability", fallback: "Capabilities")).font(.system(size: 11, weight: .bold))
                            HStack(spacing: 5) {
                                ForEach(row.capabilities, id: \.self) { cap in
                                    Text(cap)
                                        .font(.system(size: 10.5, weight: .medium))
                                        .padding(.horizontal, 7).padding(.vertical, 3)
                                        .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                                }
                            }
                        }
                        .padding(10)
                        .background(LapwingTheme.panel(scheme))
                    }
                }
            }
            .frame(width: 82, alignment: .leading)

            // Status
            HStack(spacing: 5) {
                Circle()
                    .fill(row.available ? LapwingTheme.emerald : LapwingTheme.rose)
                    .frame(width: 6, height: 6)
                Text(row.available ? model.t("models.status_available", fallback: "Available") : model.t("models.status_offline", fallback: "Disabled"))
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(LapwingTheme.labelColor(row.available ? LapwingTheme.emerald : LapwingTheme.rose, scheme))
                    .lineLimit(1)
            }
            .frame(width: 80, alignment: .leading)

            // Actions
            rowActions(modelID: row.id, firstProvider: firstProv?.id, modality: row.modality, isDefault: isDef)
                .frame(width: 152, alignment: .trailing)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
    }

    private func expandedProvidersDrawer(_ row: EnrichedRow) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("All source providers for \(row.id)")
                .font(.system(size: 10.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 220), spacing: 8)], alignment: .leading, spacing: 6) {
                ForEach(row.providers, id: \.id) { p in
                    let rec = providerMap[p.id]
                    let st = rec?.modelStatus?[row.id]
                    let provAvail = st.map { $0.available && $0.disabled != true } ?? row.available
                    let lat = st?.latencyMS
                    let pr = rec?.modelPricing?[row.id]
                    HStack(spacing: 8) {
                        ProviderGlyph(name: p.name, type: p.id, size: 17)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(p.name)
                                .font(.system(size: 11, weight: .semibold))
                                .lineLimit(1)
                            HStack(spacing: 6) {
                                Circle().fill(provAvail ? LapwingTheme.emerald : LapwingTheme.rose).frame(width: 5, height: 5)
                                Text(provAvail ? model.t("models.status_available", fallback: "Available") : model.t("models.status_offline", fallback: "Disabled"))
                                    .font(.system(size: 10))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                if let lat, lat > 0 {
                                    Text(LapwingTheme.formatLatency(lat))
                                        .font(.system(size: 10, design: .monospaced))
                                        .foregroundStyle(latencyColor(lat))
                                }
                                if let i = pr?.inputPer1M, let o = pr?.outputPer1M {
                                    Text(i == 0 && o == 0 ? model.t("models.score_free_badge", fallback: "Free") : String(format: "$%.2f/$%.2f", i, o))
                                        .font(.system(size: 10, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                            }
                        }
                        Spacer()
                        Button {
                            model.pendingProviderName = p.id
                            model.selectedTab = .providers
                        } label: {
                            Image(systemName: "arrow.up.right")
                                .font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                        .buttonStyle(.plain)
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 6)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                }
            }
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 10)
        .background(LapwingTheme.surface(scheme).opacity(0.65))
    }

    private func rowActions(modelID: String, firstProvider: String?, modality: ModalityFilter, isDefault: Bool) -> some View {
        HStack(spacing: 6) {
            if isDefault {
                HStack(spacing: 3) {
                    Image(systemName: "checkmark").font(.system(size: 9.5, weight: .bold))
                    Text(model.t("models.is_default", fallback: "Default")).font(.system(size: 11, weight: .semibold))
                }
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))
                .fixedSize()
            } else {
                Button {
                    Task { await model.setDefaultModel(modelID) }
                } label: {
                    HStack(spacing: 3) {
                        Image(systemName: "sparkles").font(.system(size: 10))
                        Text(model.t("models.set_default", fallback: "Set Default")).font(.system(size: 11, weight: .semibold))
                    }
                    .foregroundStyle(LapwingTheme.text700(scheme))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.85))
                }
                .buttonStyle(.plain)
                .fixedSize()
            }

            Button {
                model.pendingPlaygroundModel = modelID
                model.pendingPlaygroundMode = playgroundMode(for: modality)
                model.selectedTab = .playground
            } label: {
                Image(systemName: "play")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(LapwingTheme.text700(scheme))
                    .frame(width: 26, height: 25)
                    .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.panel(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.85))
            }
            .buttonStyle(.plain)
            .help(model.t("models.test_in_playground", fallback: "Test in Playground"))

            Menu {
                if !isDefault {
                    Button {
                        Task { await model.setDefaultModel(modelID) }
                    } label: {
                        Label(model.t("models.set_default", fallback: "Set Default"), systemImage: "sparkles")
                    }
                }
                Button {
                    model.pendingPlaygroundModel = modelID
                    model.pendingPlaygroundMode = playgroundMode(for: modality)
                    model.selectedTab = .playground
                } label: {
                    Label(model.t("models.test_in_playground", fallback: "Test in Playground"), systemImage: "play")
                }
                Button {
                    model.copyToClipboard(modelID)
                } label: {
                    Label(model.t("models.copy_name", fallback: "Copy Model Name"), systemImage: "doc.on.doc")
                }
                Button {
                    model.copyToClipboard(buildCurl(modelID: modelID, modality: modality))
                } label: {
                    Label(model.t("models.copy_curl", fallback: "Copy cURL"), systemImage: "terminal")
                }
                if let fp = firstProvider {
                    Divider()
                    Button {
                        model.pendingProviderName = fp
                        model.selectedTab = .providers
                    } label: {
                        Label("\(model.t("models.manage_upstream", fallback: "Manage Upstream")) (\(fp))", systemImage: "slider.horizontal.3")
                    }
                }
            } label: {
                Image(systemName: "ellipsis")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .frame(width: 24, height: 25)
                    .contentShape(Rectangle())
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .frame(width: 24)
        }
    }

    // MARK: - Pagination Footer

    private var paginationFooter: some View {
        let total = filteredAndSortedRows.count
        let shownCount = displayedRows.count
        let remaining = max(0, total - shownCount)

        return HStack(spacing: 10) {
            if paginationMode == .loadMore {
                Text(
                    model.t("providers.table_models_showing", fallback: "Showing {{shown}} of {{total}}")
                        .replacingOccurrences(of: "{{shown}}", with: "\(shownCount)")
                        .replacingOccurrences(of: "{{total}}", with: "\(total)")
                )
                    .font(.system(size: 11.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .monospacedDigit()
                if remaining > 0 {
                    Button(
                        model.t("routes.btn_show_more", fallback: "+{{count}} more")
                            .replacingOccurrences(of: "{{count}}", with: "\(min(100, remaining))")
                    ) {
                        displayLimit += 100
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                }
            } else {
                let start = total == 0 ? 0 : currentPage * 100 + 1
                let end = min((currentPage + 1) * 100, total)
                Text(
                    model.t("logs.pagination_summary", fallback: "Showing {{start}}–{{end}} of {{total}}")
                        .replacingOccurrences(of: "{{start}}", with: "\(start)")
                        .replacingOccurrences(of: "{{end}}", with: "\(end)")
                        .replacingOccurrences(of: "{{total}}", with: "\(total)")
                )
                    .font(.system(size: 11.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .monospacedDigit()
            }

            Spacer()

            if total > 100 {
                Button(model.t("logs.btn_prev_page", fallback: "Previous")) {
                    paginationMode = .paged
                    currentPage = max(0, currentPage - 1)
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                .disabled(paginationMode == .loadMore || currentPage == 0)

                Text("Page \(paginationMode == .loadMore ? 1 : currentPage + 1) / \(totalPages)")
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))

                Button(model.t("logs.btn_next_page", fallback: "Next")) {
                    if paginationMode == .loadMore {
                        paginationMode = .paged
                        currentPage = 1
                    } else {
                        currentPage = min(totalPages - 1, currentPage + 1)
                    }
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                .disabled((paginationMode == .paged && currentPage >= totalPages - 1) || total <= 100)
            }
        }
        .padding(.horizontal, 2)
    }

    // MARK: - Helpers

    private func latencyColor(_ ms: Int?) -> Color {
        guard let ms, ms > 0 else { return LapwingTheme.mutedText(scheme) }
        if ms < 1000 { return LapwingTheme.labelColor(LapwingTheme.emerald, scheme) }
        if ms < 2500 { return LapwingTheme.labelColor(LapwingTheme.amber, scheme) }
        return LapwingTheme.labelColor(LapwingTheme.rose, scheme)
    }

    private func playgroundMode(for modality: ModalityFilter) -> String {
        switch modality {
        case .image: return "image"
        case .tts, .transcribe, .music: return "audio"
        case .video: return "video"
        default: return "chat"
        }
    }

    private func buildCurl(modelID: String, modality: ModalityFilter) -> String {
        let port = model.health?.port ?? model.config?.config.port ?? "8399"
        let base = "http://127.0.0.1:\(port)"
        let hasKey = !(model.config?.config.apiKey ?? "").isEmpty
        let auth = hasKey ? " \\\n  -H 'Authorization: Bearer <YOUR_LAPWING_API_KEY>'" : ""
        switch modality {
        case .image:
            return "curl '\(base)/v1/images/generations' \\\n  -H 'Content-Type: application/json'\(auth) \\\n  -d '{\"model\":\"\(modelID)\",\"prompt\":\"A minimalist purple lapwing icon\",\"size\":\"1024x1024\"}'"
        case .tts:
            return "curl '\(base)/v1/audio/speech' \\\n  -H 'Content-Type: application/json'\(auth) \\\n  -d '{\"model\":\"\(modelID)\",\"input\":\"Hello from OpenLapwing\",\"voice\":\"alloy\",\"response_format\":\"mp3\"}' \\\n  --output speech.mp3"
        case .transcribe:
            return "curl '\(base)/v1/audio/transcriptions'\(auth) \\\n  --form-string 'model=\(modelID)' \\\n  -F 'file=@sample.wav'"
        case .music:
            return "curl '\(base)/v1/audio/music' \\\n  -H 'Content-Type: application/json'\(auth) \\\n  -d '{\"model\":\"\(modelID)\",\"prompt\":\"Warm lo-fi synth coding beat\",\"duration\":30}'"
        case .video:
            return "curl '\(base)/v1/videos' \\\n  -H 'Content-Type: application/json'\(auth) \\\n  -d '{\"model\":\"\(modelID)\",\"prompt\":\"A sleek purple bird soaring over misty mountains\",\"duration\":5,\"aspect_ratio\":\"16:9\"}'"
        default:
            return "curl '\(base)/v1/chat/completions' \\\n  -H 'Content-Type: application/json'\(auth) \\\n  -d '{\"model\":\"\(modelID)\",\"messages\":[{\"role\":\"user\",\"content\":\"Hi\"}]}'"
        }
    }

    private func loadFullCatalog() async {
        guard !catalogLoading else { return }
        catalogLoading = true
        defer { catalogLoading = false }
        var collected: [ModelEntry] = []
        var offset = 0
        let batch = 1000
        for _ in 0..<8 {
            do {
                let page = try await model.admin.models(offset: offset, limit: batch)
                collected.append(contentsOf: page.data)
                if !page.hasMore || page.data.isEmpty { break }
                offset += page.data.count
            } catch {
                break
            }
        }
        if !collected.isEmpty {
            fullCatalog = collected
            catalogLoaded = true
        }
    }
}
