import LapwingClient
import SwiftUI

struct ProvidersView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private enum FilterMode: String, CaseIterable, Identifiable {
        case all, enabled, disabled, retry
        var id: String { rawValue }
    }

    @State private var filterMode: FilterMode = .all
    @State private var selectedNames: Set<String> = []
    @State private var batchTesting = false
    @State private var batchDone = 0
    @State private var batchTotal = 0
    @State private var batchStopRequested = false
    @State private var testingOne: String? = nil
    @State private var unfreezingOne: String? = nil
    @State private var liveProbeStatus: [String: LiveProbeState] = [:]

    // Drawers & Modals
    @State private var showAddDrawer = false
    @State private var addPresetSeed: ProviderPreset? = nil
    @State private var addTemplateSeed: ProviderRecord? = nil
    @State private var detailProviderName: String? = nil
    @State private var detailStartInEdit = false
    @State private var detailInitialTab: DetailTab = .overview

    @State private var deleteTarget: ProviderRecord? = nil
    @State private var showBulkDeleteConfirm = false
    @State private var showDiscardConfirm = false
    @State private var pendingDiscardAction: (() -> Void)? = nil
    @State private var drawerDirty = false
    @StateObject private var columnStore = TableColumnStore(tableID: "providers")
    @StateObject private var rowStreamer = TableRowStreamer(viewportCap: 24, stepDelayMs: 12)

    private var providerColumns: [TableColumnSpec] {
        [
            TableColumnSpec(id: "select", title: "Select", defaultWidth: 22, minWidth: 22, maxWidth: 32, hideable: false),
            TableColumnSpec(id: "name", title: model.t("providers.col_name", fallback: "Name"), defaultWidth: 240, minWidth: 140, maxWidth: 620, hideable: false),
            TableColumnSpec(id: "type", title: model.t("providers.col_type", fallback: "Type"), defaultWidth: 210, minWidth: 100, maxWidth: 420),
            TableColumnSpec(id: "enabled", title: model.t("providers.col_enabled", fallback: "Enabled"), defaultWidth: 118, minWidth: 70, maxWidth: 260),
            TableColumnSpec(id: "tested", title: model.t("providers.col_usable_models", fallback: "Tested"), defaultWidth: 86, minWidth: 60, maxWidth: 200),
            TableColumnSpec(id: "status", title: model.t("providers.col_connection", fallback: "Status"), defaultWidth: 140, minWidth: 80, maxWidth: 320),
            TableColumnSpec(id: "actions", title: model.t("providers.col_actions", fallback: "Actions"), defaultWidth: 60, minWidth: 48, maxWidth: 140, hideable: false),
        ]
    }

    private func pCol(_ id: String, in cols: [TableColumnSpec]) -> TableColumnSpec {
        cols.first(where: { $0.id == id }) ?? cols[0]
    }

    fileprivate enum DetailTab: String, CaseIterable { case overview, logs }

    private struct LiveProbeState {
        var testing: Bool = false
        var ok: Bool? = nil
        var latencyMS: Int? = nil
        var error: String? = nil
    }

    private var allProviders: [ProviderRecord] {
        model.config?.config.providers ?? []
    }

    private var activeSet: Set<String>? {
        guard let list = model.config?.config.activeProviders else { return nil }
        return Set(list.map { $0.lowercased() })
    }

    private func isActive(_ p: ProviderRecord) -> Bool {
        guard let set = activeSet else { return true }
        return set.contains(p.name.lowercased())
    }

    private func needsRetry(_ p: ProviderRecord) -> Bool {
        if let lp = liveProbeStatus[p.name], lp.ok == false { return true }
        if let stat = model.stats?.providers?.first(where: { $0.name == p.name }),
           stat.status == "degraded" || stat.status == "offline" || stat.status == "error" {
            return true
        }
        return false
    }

    private func isUntested(_ p: ProviderRecord) -> Bool {
        if liveProbeStatus[p.name]?.ok != nil { return false }
        let statuses = p.modelStatus?.values ?? [:].values
        return !statuses.contains { $0.updatedAt != nil && ($0.updatedAt ?? 0) > 0 }
    }

    private var enabledCount: Int { allProviders.filter { isActive($0) }.count }
    private var disabledCount: Int { allProviders.count - enabledCount }
    private var retryCount: Int { allProviders.filter { needsRetry($0) }.count }
    private var untestedProviders: [ProviderRecord] { allProviders.filter { isActive($0) && isUntested($0) } }

    private var filteredProviders: [ProviderRecord] {
        switch filterMode {
        case .all: return allProviders
        case .enabled: return allProviders.filter { isActive($0) }
        case .disabled: return allProviders.filter { !isActive($0) }
        case .retry: return allProviders.filter { needsRetry($0) }
        }
    }

    private var detailProvider: ProviderRecord? {
        guard let name = detailProviderName else { return nil }
        return allProviders.first { $0.name == name }
    }

    var body: some View {
        ZStack {
            VStack(alignment: .leading, spacing: 14) {
                headerBar

                FrozenProvidersBannerView(compact: true) {
                    openAddDrawer()
                }

                filterBar
                tableCard
            }
            .padding(.horizontal, 24)
            .padding(.vertical, 20)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            // Add Upstream 2-column split drawer
            if showAddDrawer {
                SlideOverDrawer(width: 780, onClose: { attemptCloseAddDrawer() }) {
                    AddProviderDrawerContent(
                        initialPreset: addPresetSeed,
                        templateProvider: addTemplateSeed,
                        existingNames: Set(allProviders.map { $0.name.lowercased() }),
                        onDirtyChange: { drawerDirty = $0 },
                        onCancel: { attemptCloseAddDrawer() },
                        onSave: { record, enableAfter in
                            let err = await saveProvider(record, isNew: true, enableOverride: enableAfter)
                            if err == nil {
                                drawerDirty = false
                                showAddDrawer = false
                                addPresetSeed = nil
                                addTemplateSeed = nil
                            }
                            return err
                        }
                    )
                }
                .zIndex(100)
            }

            // Provider Detail drawer
            if let p = detailProvider {
                SlideOverDrawer(width: 672, onClose: { attemptCloseDetailDrawer() }) {
                    ProviderDetailDrawerContent(
                        provider: p,
                        isEnabled: isActive(p),
                        initialTab: detailInitialTab,
                        startInEdit: detailStartInEdit,
                        onDirtyChange: { drawerDirty = $0 },
                        onClose: { attemptCloseDetailDrawer() },
                        onSave: { updated in
                            await saveProvider(updated, isNew: false, enableOverride: nil)
                        },
                        onRequestDelete: {
                            deleteTarget = p
                        },
                        onDuplicate: {
                            detailProviderName = nil
                            addTemplateSeed = p
                            addPresetSeed = inferPreset(for: p)
                            drawerDirty = false
                            showAddDrawer = true
                        }
                    )
                }
                .zIndex(100)
            }

            // Delete confirm dialog
            if let target = deleteTarget {
                CenteredModal(width: 440, onClose: { deleteTarget = nil }) {
                    ConfirmDialogView(
                        title: model.t("providers.delete_title", fallback: "Delete provider?"),
                        subtitle: target.label?.isEmpty == false ? "\(target.name) · \(target.label!)" : target.name,
                        description: model.t(
                            "providers.delete_confirm",
                            fallback: "This removes {{name}}, its model statuses, and its stored credentials from OpenLapwing. Routing chains referencing it may fall back to other providers."
                        ).replacingOccurrences(of: "{{name}}", with: target.name),
                        icon: "trash.fill",
                        confirmLabel: model.t("providers.btn_delete", fallback: "Delete provider"),
                        variant: .danger,
                        onConfirm: {
                            let name = target.name
                            deleteTarget = nil
                            if detailProviderName == name { detailProviderName = nil; drawerDirty = false }
                            Task { await deleteProviders([name]) }
                        },
                        onCancel: { deleteTarget = nil }
                    )
                }
                .zIndex(200)
            }

            // Bulk delete confirm dialog
            if showBulkDeleteConfirm {
                CenteredModal(width: 440, onClose: { showBulkDeleteConfirm = false }) {
                    ConfirmDialogView(
                        title: model.t("providers.bulk_delete_title", fallback: "Delete \(selectedNames.count) provider(s)?"),
                        description: model.t(
                            "providers.bulk_delete_confirm",
                            fallback: "This permanently removes the selected providers and their stored credentials from OpenLapwing."
                        ).replacingOccurrences(of: "{{count}}", with: "\(selectedNames.count)"),
                        icon: "trash.fill",
                        confirmLabel: model.t("providers.btn_delete_selected", fallback: "Delete \(selectedNames.count)")
                            .replacingOccurrences(of: "{{count}}", with: "\(selectedNames.count)"),
                        variant: .danger,
                        onConfirm: {
                            let targets = Array(selectedNames)
                            showBulkDeleteConfirm = false
                            Task { await deleteProviders(targets) }
                        },
                        onCancel: { showBulkDeleteConfirm = false }
                    )
                }
                .zIndex(200)
            }

            // Discard unsaved changes dialog
            if showDiscardConfirm {
                CenteredModal(width: 420, onClose: { showDiscardConfirm = false; pendingDiscardAction = nil }) {
                    ConfirmDialogView(
                        title: model.t("providers.discard_title", fallback: "Discard unsaved changes?"),
                        description: "You have unsaved edits in this drawer. Leaving now will discard them.",
                        icon: "exclamationmark.triangle.fill",
                        confirmLabel: model.t("providers.discard", fallback: "Discard changes"),
                        cancelLabel: model.t("providers.keep_editing", fallback: "Keep editing"),
                        variant: .warning,
                        onConfirm: {
                            showDiscardConfirm = false
                            drawerDirty = false
                            pendingDiscardAction?()
                            pendingDiscardAction = nil
                        },
                        onCancel: {
                            showDiscardConfirm = false
                            pendingDiscardAction = nil
                        }
                    )
                }
                .zIndex(250)
            }
        }
        .animation(.easeInOut(duration: 0.18), value: showAddDrawer)
        .animation(.easeInOut(duration: 0.18), value: detailProviderName != nil)
        .onAppear {
            consumePendingNavigation()
        }
        .onChange(of: model.pendingAddProvider) { _, newVal in
            if newVal { consumePendingNavigation() }
        }
        .onChange(of: model.pendingProviderName) { _, newVal in
            if newVal != nil { consumePendingNavigation() }
        }
    }

    private func consumePendingNavigation() {
        if model.pendingAddProvider {
            model.pendingAddProvider = false
            openAddDrawer()
        } else if let target = model.pendingProviderName {
            model.pendingProviderName = nil
            detailInitialTab = .overview
            detailStartInEdit = false
            detailProviderName = target
        }
    }

    private func openAddDrawer(preset: ProviderPreset? = nil, template: ProviderRecord? = nil) {
        addPresetSeed = preset ?? ProviderPreset.all.first
        addTemplateSeed = template
        drawerDirty = false
        showAddDrawer = true
    }

    private func attemptCloseAddDrawer() {
        if drawerDirty {
            pendingDiscardAction = {
                showAddDrawer = false
                addPresetSeed = nil
                addTemplateSeed = nil
            }
            showDiscardConfirm = true
        } else {
            showAddDrawer = false
            addPresetSeed = nil
            addTemplateSeed = nil
        }
    }

    private func attemptCloseDetailDrawer() {
        if drawerDirty {
            pendingDiscardAction = {
                detailProviderName = nil
                detailStartInEdit = false
            }
            showDiscardConfirm = true
        } else {
            detailProviderName = nil
            detailStartInEdit = false
        }
    }

    // MARK: - Header & Filter Bar

    private var headerBar: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 3) {
                Text(model.t("providers.title", fallback: "Upstream Providers"))
                    .font(.system(size: 21, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("providers.subtitle", fallback: "Manage upstream model providers, credentials, and availability"))
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.text500(scheme))
            }
            Spacer()
            HStack(spacing: 9) {
                if !selectedNames.isEmpty {
                    Button {
                        showBulkDeleteConfirm = true
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "trash").font(.system(size: 11.5))
                            Text(
                                model.t("providers.btn_delete_selected", fallback: "Delete Selected ({{count}})")
                                    .replacingOccurrences(of: "{{count}}", with: "\(selectedNames.count)")
                            )
                        }
                    }
                    .buttonStyle(DangerButtonStyle())
                    .fixedSize()
                }

                if batchTesting {
                    Button {
                        batchStopRequested = true
                    } label: {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.mini).scaleEffect(0.8)
                            let prog = model.t("providers.btn_testing_progress", fallback: "Testing {{done}}/{{total}}")
                                .replacingOccurrences(of: "{{done}}", with: "\(batchDone)")
                                .replacingOccurrences(of: "{{total}}", with: "\(batchTotal)")
                            Text("\(prog) · \(model.t("providers.btn_stop_test", fallback: "Stop"))")
                        }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.amber))
                    .fixedSize()
                } else {
                    let count = selectedNames.isEmpty ? allProviders.count : selectedNames.count
                    let label = selectedNames.isEmpty
                        ? model.t("providers.btn_test_all", fallback: "Test Connectivity ({{count}})").replacingOccurrences(of: "{{count}}", with: "\(count)")
                        : model.t("providers.btn_test_selected", fallback: "Test Selected ({{count}})").replacingOccurrences(of: "{{count}}", with: "\(count)")
                    Button {
                        let targets = selectedNames.isEmpty ? allProviders.map(\.name) : Array(selectedNames)
                        Task { await runBatchTest(targets) }
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: "wifi").font(.system(size: 11.5))
                            Text(label)
                        }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(allProviders.isEmpty)
                    .fixedSize()
                }

                Button {
                    openAddDrawer()
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "plus").font(.system(size: 11.5, weight: .bold))
                        Text(model.t("providers.add_upstream", fallback: "Add Upstream"))
                    }
                }
                .buttonStyle(PrimaryVioletButtonStyle())
                .fixedSize()
            }
        }
    }

    private var filterBar: some View {
        HStack(spacing: 8) {
            HStack(spacing: 4) {
                filterPill(.all, title: model.t("providers.filter_all", fallback: "All"), count: allProviders.count, dotColor: nil)
                filterPill(.enabled, title: model.t("providers.tab_enabled", fallback: "Enabled"), count: enabledCount, dotColor: LapwingTheme.emerald)
                filterPill(.disabled, title: model.t("providers.tab_inactive", fallback: "Disabled"), count: disabledCount, dotColor: LapwingTheme.text400(scheme))
                if retryCount > 0 || filterMode == .retry {
                    filterPill(.retry, title: model.t("providers.pill_needs_retry", fallback: "Needs retry"), count: retryCount, dotColor: LapwingTheme.rose)
                }
            }
            Spacer()
            if !untestedProviders.isEmpty && !batchTesting {
                HStack(spacing: 8) {
                    Text(
                        model.t("providers.badge_pending_short", fallback: "{{count}} untested")
                            .replacingOccurrences(of: "{{count}}", with: "\(untestedProviders.count)")
                    )
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                    Button {
                        Task { await runBatchTest(untestedProviders.map(\.name)) }
                    } label: {
                        Text(
                            model.t("providers.btn_test_untested", fallback: "Test {{count}} now")
                                .replacingOccurrences(of: "{{count}}", with: "\(untestedProviders.count)")
                        )
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(Capsule().fill(LapwingTheme.tint50(LapwingTheme.violet500, scheme)))
                            .overlay(Capsule().strokeBorder(LapwingTheme.tint200(LapwingTheme.violet500, scheme), lineWidth: 0.75))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(LapwingTheme.panel(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    private func filterPill(_ mode: FilterMode, title: String, count: Int, dotColor: Color?) -> some View {
        let active = filterMode == mode
        return Button {
            filterMode = mode
        } label: {
            HStack(spacing: 6) {
                if let dotColor {
                    Circle().fill(dotColor).frame(width: 6, height: 6)
                }
                Text(title)
                    .font(.system(size: 12, weight: active ? .semibold : .medium))
                Text("\(count)")
                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                    .foregroundStyle(active ? LapwingTheme.text700(scheme) : LapwingTheme.text400(scheme))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Capsule().fill(active ? LapwingTheme.slate100(scheme) : Color.clear))
            }
            .foregroundStyle(active ? LapwingTheme.text900(scheme) : LapwingTheme.text500(scheme))
            .padding(.horizontal, 11)
            .padding(.vertical, 5)
            .background(Capsule().fill(active ? LapwingTheme.surface(scheme) : Color.clear))
            .overlay(Capsule().strokeBorder(active ? LapwingTheme.border(scheme) : Color.clear, lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    // MARK: - 7-Column Table

    private var tableCard: some View {
        let rows = filteredProviders
        let allVisibleSelected = !rows.isEmpty && rows.allSatisfy { selectedNames.contains($0.name) }
        let someSelected = !rows.isEmpty && rows.contains { selectedNames.contains($0.name) } && !allVisibleSelected
        let cols = providerColumns
        let spacing: CGFloat = 12
        let hPad: CGFloat = 16
        let contentWidth = columnStore.totalWidth(for: cols, spacing: spacing, horizontalPadding: hPad)
        let selectSpec = pCol("select", in: cols)
        let nameSpec = pCol("name", in: cols)
        let typeSpec = pCol("type", in: cols)
        let enabledSpec = pCol("enabled", in: cols)
        let testedSpec = pCol("tested", in: cols)
        let statusSpec = pCol("status", in: cols)
        let actionsSpec = pCol("actions", in: cols)

        return LapwingCard(padding: 0, cornerRadius: 16) {
            GeometryReader { geo in
                let tableWidth = max(geo.size.width, contentWidth)
                let extra = max(0, tableWidth - contentWidth)
                ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                    VStack(spacing: 0) {
                        // Header
                        HStack(spacing: spacing) {
                            LapwingCheckbox(
                                checked: Binding(
                                    get: { allVisibleSelected },
                                    set: { on in
                                        if on {
                                            for r in rows { selectedNames.insert(r.name) }
                                        } else {
                                            for r in rows { selectedNames.remove(r.name) }
                                        }
                                    }
                                ),
                                indeterminate: someSelected
                            )
                            .frame(width: columnStore.width(for: selectSpec))

                            ResizableColumnHeaderCell(store: columnStore, spec: nameSpec, alignment: .leading, extraWidth: extra) {
                                Text(nameSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                            }

                            if columnStore.isVisible(typeSpec) {
                                ResizableColumnHeaderCell(store: columnStore, spec: typeSpec, alignment: .leading) {
                                    Text(typeSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                            if columnStore.isVisible(enabledSpec) {
                                ResizableColumnHeaderCell(store: columnStore, spec: enabledSpec, alignment: .leading) {
                                    Text(enabledSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                            if columnStore.isVisible(testedSpec) {
                                ResizableColumnHeaderCell(store: columnStore, spec: testedSpec, alignment: .trailing) {
                                    Text(testedSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                                }
                            }
                            if columnStore.isVisible(statusSpec) {
                                ResizableColumnHeaderCell(store: columnStore, spec: statusSpec, alignment: .leading) {
                                    Text(statusSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                            ResizableColumnHeaderCell(store: columnStore, spec: actionsSpec, alignment: .trailing) {
                                Text(actionsSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                            }
                        }
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .padding(.horizontal, hPad)
                        .padding(.vertical, 11)
                        .background(LapwingTheme.surface(scheme).opacity(0.65))
                        .columnVisibilityMenu(store: columnStore, columns: cols.filter { $0.id != "select" })

                        Divider().background(LapwingTheme.border(scheme))

                        if rows.isEmpty {
                            VStack(spacing: 10) {
                                Image(systemName: "square.stack.3d.up")
                                    .font(.system(size: 28))
                                    .foregroundStyle(LapwingTheme.text400(scheme))
                                Text(allProviders.isEmpty ? model.t("providers.empty_providers", fallback: "No upstream providers configured yet.") : model.t("providers.empty_filtered", fallback: "No providers match this filter."))
                                    .font(.system(size: 13, weight: .medium))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                if allProviders.isEmpty {
                                    Button("+ \(model.t("providers.add_upstream", fallback: "Add Upstream"))") { openAddDrawer() }
                                        .buttonStyle(PrimaryVioletButtonStyle())
                                }
                            }
                            .frame(maxWidth: .infinity, minHeight: 220)
                            .padding(24)
                        } else {
                            ScrollView(.vertical) {
                                LazyVStack(spacing: 0) {
                                    ForEach(rowStreamer.slice(rows)) { p in
                                        providerTableRow(p, cols: cols, extraNameWidth: extra)
                                        Divider().background(LapwingTheme.borderSubtle(scheme))
                                    }
                                }
                            }
                            .streamRows(rowStreamer, count: rows.count, signature: "providers")
                        }
                    }
                    .frame(width: tableWidth, alignment: .leading)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
    }

    private func providerTableRow(_ p: ProviderRecord, cols: [TableColumnSpec], extraNameWidth: CGFloat) -> some View {
        let enabled = isActive(p)
        let frozen = model.frozenProviders.first { $0.provider == p.name }
        let totalModels = p.models?.count ?? 0
        let statuses = p.modelStatus?.values.map { $0 } ?? []
        let verifiedCount = statuses.filter { $0.available && $0.disabled != true }.count
        let missingKey = isMissingCredentials(p)
        let isLocal = isLocalEndpoint(p.baseURL)
        let displayName = (p.label?.isEmpty == false) ? "\(p.name) · \(p.label!)" : p.name
        let latestCheckedUnix = statuses.compactMap(\.updatedAt).max() ?? p.modelsFetchedAt
        let selectSpec = pCol("select", in: cols)
        let nameSpec = pCol("name", in: cols)
        let typeSpec = pCol("type", in: cols)
        let enabledSpec = pCol("enabled", in: cols)
        let testedSpec = pCol("tested", in: cols)
        let statusSpec = pCol("status", in: cols)
        let actionsSpec = pCol("actions", in: cols)

        return HStack(spacing: 12) {
            LapwingCheckbox(
                checked: Binding(
                    get: { selectedNames.contains(p.name) },
                    set: { on in
                        if on { selectedNames.insert(p.name) } else { selectedNames.remove(p.name) }
                    }
                )
            )
            .frame(width: columnStore.width(for: selectSpec))

            // Col 2: Name
            HStack(spacing: 10) {
                ProviderGlyph(name: p.label ?? p.name, type: p.type, size: 22)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(displayName)
                            .font(.system(size: 12.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                            .lineLimit(1)
                        if p.free == true {
                            StatusPill(text: model.t("providers.modal_model_tier_free", fallback: "Free"), color: LapwingTheme.emerald)
                        } else if p.free == false {
                            StatusPill(text: model.t("providers.modal_model_tier_paid", fallback: "Paid"), color: LapwingTheme.amber)
                        }
                        if let exp = p.apiKeyExpiresAt, !exp.isEmpty {
                            StatusPill(text: "Exp \(exp)", color: isExpiredOrSoon(exp) ? LapwingTheme.rose : LapwingTheme.amber)
                        }
                    }
                    if (p.paygAmount ?? 0) > 0 || (p.monthlyAmount ?? 0) > 0 {
                        HStack(spacing: 5) {
                            if let payg = p.paygAmount, payg > 0 {
                                Text(String(format: "PAYG $%.2f", payg))
                                    .font(.system(size: 9.5, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                    .padding(.horizontal, 5).padding(.vertical, 1)
                                    .background(RoundedRectangle(cornerRadius: 4).fill(LapwingTheme.slate100(scheme)))
                            }
                            if let mo = p.monthlyAmount, mo > 0 {
                                Text(String(format: "$%.2f/mo", mo))
                                    .font(.system(size: 9.5, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                    .padding(.horizontal, 5).padding(.vertical, 1)
                                    .background(RoundedRectangle(cornerRadius: 4).fill(LapwingTheme.slate100(scheme)))
                            }
                        }
                    }
                }
            }
            .frame(width: columnStore.width(for: nameSpec) + extraNameWidth, alignment: .leading)
            .clipped()

            // Col 3: Type
            if columnStore.isVisible(typeSpec) {
                HStack(spacing: 5) {
                    StatusPill(text: LapwingTheme.protocolDisplayName(p.type), color: LapwingTheme.sky)
                    let srcLabel = isLocal
                        ? model.t("providers.source_local", fallback: "Local")
                        : ((p.source?.lowercased() == "imported") ? model.t("providers.source_imported", fallback: "Imported") : "Manual")
                    Text(srcLabel)
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                        .overlay(Capsule().strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 0.75))
                        .fixedSize()
                    if isVertexType(p.type), let loc = p.location, !loc.isEmpty {
                        Text(loc)
                            .font(.system(size: 9.5, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                            .lineLimit(1)
                    }
                }
                .frame(width: columnStore.width(for: typeSpec), alignment: .leading)
                .clipped()
            }

            // Col 4: Enabled + Missing key + Frozen chip
            if columnStore.isVisible(enabledSpec) {
                HStack(spacing: 6) {
                    LapwingSwitch(
                        isOn: Binding(
                            get: { enabled },
                            set: { newVal in Task { await toggleProvider(p.name, enabled: newVal) } }
                        ),
                        activeColor: LapwingTheme.emerald
                    )
                    if missingKey {
                        Button(model.t("providers.btn_add_api_key", fallback: "Add key")) {
                            detailInitialTab = .overview
                            detailStartInEdit = true
                            detailProviderName = p.name
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.tint50(LapwingTheme.amber, scheme)))
                        .fixedSize()
                    } else if let frozen {
                        Button {
                            unfreezingOne = p.name
                            Task {
                                await model.unfreeze(p.name)
                                unfreezingOne = nil
                            }
                        } label: {
                            HStack(spacing: 3) {
                                Image(systemName: "snowflake").font(.system(size: 9))
                                Text(unfreezingOne == p.name ? "…" : LapwingTheme.formatDuration(max(1000, frozen.remainingMS)))
                                    .font(.system(size: 9.5, weight: .semibold, design: .monospaced))
                            }
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2.5)
                            .background(Capsule().fill(LapwingTheme.tint50(LapwingTheme.amber, scheme)))
                            .overlay(Capsule().strokeBorder(LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 0.75))
                        }
                        .buttonStyle(.plain)
                        .help(model.t("frozen.btn_unfreeze_now", fallback: "Click to unfreeze"))
                        .fixedSize()
                    }
                }
                .frame(width: columnStore.width(for: enabledSpec), alignment: .leading)
                .clipped()
            }

            // Col 5: Tested
            if columnStore.isVisible(testedSpec) {
                HStack(spacing: 5) {
                    Text(totalModels == 0 ? "0" : "\(verifiedCount)")
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    if totalModels > verifiedCount && totalModels > 0 {
                        Text("/\(totalModels)")
                            .font(.system(size: 10.5, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                    Button {
                        Task { await testSingle(p.name) }
                    } label: {
                        Image(systemName: testingOne == p.name ? "hourglass" : "bolt.fill")
                            .font(.system(size: 10))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                            .padding(4)
                    }
                    .buttonStyle(.plain)
                    .help("Quick connectivity test")
                    .disabled(testingOne != nil)
                }
                .frame(width: columnStore.width(for: testedSpec), alignment: .trailing)
                .clipped()
            }

            // Col 6: Status
            if columnStore.isVisible(statusSpec) {
                statusCell(p, totalModels: totalModels, latestCheckedUnix: latestCheckedUnix)
                    .frame(width: columnStore.width(for: statusSpec), alignment: .leading)
                    .clipped()
            }

            // Col 7: Actions Menu
            Menu {
                if frozen != nil {
                    Button {
                        Task { await model.unfreeze(p.name) }
                    } label: {
                        Label(model.t("frozen.btn_unfreeze_now", fallback: "Unfreeze Now"), systemImage: "snowflake")
                    }
                }
                Button {
                    Task { await testSingle(p.name) }
                } label: {
                    Label(model.t("providers.btn_test_conn", fallback: "Test Connection"), systemImage: "wifi")
                }
                Button {
                    detailInitialTab = .overview
                    detailStartInEdit = false
                    detailProviderName = p.name
                } label: {
                    Label(model.t("providers.menu_test_all_models", fallback: "Test all models"), systemImage: "bolt.fill")
                }
                Divider()
                Button {
                    detailInitialTab = .overview
                    detailStartInEdit = false
                    detailProviderName = p.name
                } label: {
                    Label(model.t("providers.tab_overview", fallback: "Overview"), systemImage: "info.circle")
                }
                Button {
                    if let first = p.models?.first {
                        model.pendingPlaygroundModel = first
                    }
                    model.selectedTab = .playground
                } label: {
                    Label(model.t("providers.btn_open_playground", fallback: "Open in Playground"), systemImage: "play.circle")
                }
                if let url = p.baseURL, !url.isEmpty {
                    Button {
                        model.copyToClipboard(url)
                    } label: {
                        Label(model.t("common.copy", fallback: "Copy URL"), systemImage: "doc.on.doc")
                    }
                }
                Button {
                    openAddDrawer(preset: inferPreset(for: p), template: p)
                } label: {
                    Label(model.t("providers.menu_add_same_type", fallback: "Add Account of Same Type"), systemImage: "plus.square.on.square")
                }
                Button {
                    detailInitialTab = .overview
                    detailStartInEdit = true
                    detailProviderName = p.name
                } label: {
                    Label(model.t("providers.btn_edit", fallback: "Edit"), systemImage: "pencil")
                }
                Divider()
                Button(role: .destructive) {
                    deleteTarget = p
                } label: {
                    Label(model.t("providers.btn_delete", fallback: "Delete provider"), systemImage: "trash")
                }
            } label: {
                Image(systemName: "ellipsis")
                    .font(.system(size: 13, weight: .bold))
                    .foregroundStyle(LapwingTheme.text400(scheme))
                    .frame(width: 28, height: 24)
                    .contentShape(Rectangle())
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .frame(width: columnStore.width(for: actionsSpec), alignment: .trailing)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .contentShape(Rectangle())
        .onTapGesture {
            detailInitialTab = .overview
            detailStartInEdit = false
            detailProviderName = p.name
        }
    }

    @ViewBuilder
    private func statusCell(_ p: ProviderRecord, totalModels: Int, latestCheckedUnix: Int64?) -> some View {
        if let lp = liveProbeStatus[p.name], lp.testing {
            HStack(spacing: 5) {
                ProgressView().controlSize(.mini).scaleEffect(0.75)
                Text(model.t("common.testing", fallback: "Testing…"))
                    .font(.system(size: 11))
                    .foregroundStyle(LapwingTheme.text400(scheme))
            }
        } else if let lp = liveProbeStatus[p.name], lp.ok == true {
            HStack(spacing: 4) {
                Image(systemName: "checkmark")
                    .font(.system(size: 10, weight: .bold))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                Text(lp.latencyMS.map { "OK · \($0)ms" } ?? "OK")
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
            }
        } else if let lp = liveProbeStatus[p.name], lp.ok == false {
            StatusPill(text: classifyProbeError(lp.error), color: LapwingTheme.rose, dot: true)
                .help(lp.error ?? "Failed")
        } else if totalModels == 0 {
            Button(model.t("providers.btn_fetch_models_row", fallback: "Fetch models")) {
                detailInitialTab = .overview
                detailStartInEdit = false
                detailProviderName = p.name
            }
            .buttonStyle(.plain)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
        } else if let unix = latestCheckedUnix, unix > 0 {
            HStack(spacing: 4) {
                Image(systemName: "checkmark")
                    .font(.system(size: 10, weight: .bold))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                Text(LapwingTheme.shortDate(unix))
                    .font(.system(size: 11, weight: .medium, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text500(scheme))
            }
        } else {
            Button(model.t("providers.btn_test_row", fallback: "Test")) {
                Task { await testSingle(p.name) }
            }
            .buttonStyle(.plain)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
        }
    }

    // MARK: - Actions

    private func toggleProvider(_ name: String, enabled: Bool) async {
        guard var dev = model.config?.config else { return }
        var active = Set(dev.activeProviders ?? (dev.providers ?? []).map(\.name))
        if enabled { active.insert(name) } else { active.remove(name) }
        dev.activeProviders = Array(active).sorted()
        _ = await model.saveDeviceConfig(dev)
    }

    private func saveProvider(_ record: ProviderRecord, isNew: Bool, enableOverride: Bool?) async -> String? {
        guard var dev = model.config?.config else { return "Configuration not loaded" }
        var list = dev.providers ?? []
        if isNew {
            if list.contains(where: { $0.name.lowercased() == record.name.lowercased() }) {
                return "Provider '\(record.name)' already exists."
            }
            list.append(record)
            var active = dev.activeProviders ?? list.dropLast().map(\.name)
            if enableOverride == true {
                if !active.contains(where: { $0.lowercased() == record.name.lowercased() }) {
                    active.append(record.name)
                }
                dev.activeProviders = active
            } else if enableOverride == false {
                dev.activeProviders = active.filter { $0.lowercased() != record.name.lowercased() }
            }
        } else if let idx = list.firstIndex(where: { $0.name == record.name }) {
            list[idx] = record
        } else {
            list.append(record)
        }
        dev.providers = list
        return await model.saveDeviceConfig(dev) ? nil : (model.errorMessage ?? "Save failed")
    }

    private func deleteProviders(_ names: [String]) async {
        guard var dev = model.config?.config else { return }
        let dropSet = Set(names)
        dev.providers = (dev.providers ?? []).filter { !dropSet.contains($0.name) }
        dev.activeProviders = (dev.activeProviders ?? []).filter { !dropSet.contains($0) }
        selectedNames.subtract(dropSet)
        _ = await model.saveDeviceConfig(dev)
    }

    private func testSingle(_ name: String) async {
        testingOne = name
        liveProbeStatus[name] = LiveProbeState(testing: true)
        defer { testingOne = nil }
        do {
            let res = try await model.admin.testProvider(name)
            let ok = res.status == "healthy" && (res.error ?? "").isEmpty
            liveProbeStatus[name] = LiveProbeState(testing: false, ok: ok, latencyMS: res.latencyMS, error: res.error)
            model.statusMessage = "\(name): \(res.status ?? "done")\(res.latencyMS.map { " (\($0)ms)" } ?? "")"
            await model.fetchConfig()
            await model.fetchRoutes()
            await model.fetchStats()
        } catch {
            liveProbeStatus[name] = LiveProbeState(testing: false, ok: false, error: error.localizedDescription)
            model.errorMessage = error.localizedDescription
        }
    }

    private func runBatchTest(_ targets: [String]) async {
        guard !targets.isEmpty else { return }
        batchTesting = true
        batchStopRequested = false
        batchDone = 0
        batchTotal = targets.count
        var okCount = 0
        for name in targets {
            if batchStopRequested { break }
            liveProbeStatus[name] = LiveProbeState(testing: true)
            do {
                let res = try await model.admin.testProvider(name)
                let ok = res.status == "healthy" && (res.error ?? "").isEmpty
                if ok { okCount += 1 }
                liveProbeStatus[name] = LiveProbeState(testing: false, ok: ok, latencyMS: res.latencyMS, error: res.error)
            } catch {
                liveProbeStatus[name] = LiveProbeState(testing: false, ok: false, error: error.localizedDescription)
            }
            batchDone += 1
        }
        batchTesting = false
        model.statusMessage = batchStopRequested
            ? "Stopped after \(batchDone)/\(batchTotal) (\(okCount) healthy)"
            : "Tested \(batchDone) provider(s): \(okCount) healthy"
        await model.fetchConfig()
        await model.fetchRoutes()
        await model.fetchStats()
    }
}

// MARK: - Helpers

private func isVertexType(_ raw: String?) -> Bool {
    let t = (raw ?? "").lowercased()
    return t == "gcp_vertex_ai" || t == "vertex_ai" || t == "gcp" || t == "vertex"
}

private func isLocalEndpoint(_ raw: String?) -> Bool {
    let s = (raw ?? "").trimmingCharacters(in: .whitespaces).lowercased()
    return s.hasPrefix("http://127.0.0.1") || s.hasPrefix("http://localhost") || s.hasPrefix("http://[::1]")
}

private func isMissingCredentials(_ p: ProviderRecord) -> Bool {
    if isLocalEndpoint(p.baseURL) { return false }
    if isVertexType(p.type) {
        return (p.apiKey ?? "").trimmingCharacters(in: .whitespaces).isEmpty
            && (p.credentialsJSON ?? "").trimmingCharacters(in: .whitespaces).isEmpty
    }
    return (p.apiKey ?? "").trimmingCharacters(in: .whitespaces).isEmpty
}

private func classifyProbeError(_ raw: String?) -> String {
    let m = (raw ?? "").lowercased()
    if m.contains("timeout") || m.contains("timed out") || m.contains("deadline") { return "Timeout" }
    if m.contains("429") || m.contains("rate limit") || m.contains("quota") { return "Rate limit" }
    if m.contains("401") || m.contains("403") || m.contains("auth") || m.contains("unauthorized") || m.contains("invalid api key") { return "Auth" }
    return "Failed"
}

private func isExpiredOrSoon(_ dateStr: String) -> Bool {
    let df = DateFormatter()
    df.dateFormat = "yyyy-MM-dd"
    guard let d = df.date(from: String(dateStr.prefix(10))) else { return false }
    return d.timeIntervalSinceNow < 7 * 86400
}

private func inferPreset(for p: ProviderRecord) -> ProviderPreset {
    let u = (p.baseURL ?? "").lowercased()
    let t = (p.type ?? "").lowercased()
    if isVertexType(t) { return ProviderPreset.all.first { $0.id == "vertex" }! }
    if t == "google_ai_studio" || u.contains("generativelanguage.googleapis.com") {
        return ProviderPreset.all.first { $0.id == "aistudio" }!
    }
    if t == "anthropic" || u.contains("anthropic.com") {
        return ProviderPreset.all.first { $0.id == "anthropic" }!
    }
    if u.contains("deepseek.com") { return ProviderPreset.all.first { $0.id == "deepseek" }! }
    if u.contains("openrouter.ai") { return ProviderPreset.all.first { $0.id == "openrouter" }! }
    if u.contains("groq.com") { return ProviderPreset.all.first { $0.id == "groq" }! }
    if u.contains("mistral.ai") { return ProviderPreset.all.first { $0.id == "mistral" }! }
    if u.contains("nvidia.com") { return ProviderPreset.all.first { $0.id == "nvidia" }! }
    if u.contains("cloudflare.com") { return ProviderPreset.all.first { $0.id == "cloudflare" }! }
    if u.contains("fal.run") || t == "fal" { return ProviderPreset.all.first { $0.id == "fal" }! }
    if u.contains("kie.ai") || t == "kie" { return ProviderPreset.all.first { $0.id == "kie" }! }
    if u.contains("replicate.com") || t == "replicate" { return ProviderPreset.all.first { $0.id == "replicate" }! }
    if u.contains("seeapi.com") || t == "seeapi" { return ProviderPreset.all.first { $0.id == "seeapi" }! }
    if t == "openai_responses" { return ProviderPreset.all.first { $0.id == "openai_responses" }! }
    if u.contains("api.openai.com") { return ProviderPreset.all.first { $0.id == "openai_chat" }! }
    return ProviderPreset.all.last!
}

private let allProtocolOptions: [String] = [
    "openai_compatible",
    "openai_chat",
    "openai_responses",
    "anthropic",
    "google_ai_studio",
    "gcp_vertex_ai",
    "fal",
    "kie",
    "replicate",
    "seeapi",
]

private func isFreeModelName(_ name: String) -> Bool {
    let l = name.lowercased()
    return l.hasSuffix(":free") || l.contains("-free") || l.contains("/free")
}

private func isMultimodalModelName(_ name: String) -> Bool {
    let l = name.lowercased()
    return l.contains("imagen") || l.contains("dall-e") || l.contains("flux")
        || l.contains("veo") || l.contains("kling") || l.contains("sora")
        || l.contains("tts") || l.contains("whisper") || l.contains("suno")
        || l.contains("audio") || l.contains("video") || l.contains("image")
        || l.contains("nano-banana") || l.contains("seedance")
}

private func uniqueSlug(base: String, existing: Set<String>) -> String {
    let clean = base.lowercased().replacingOccurrences(of: " ", with: "-")
    if !existing.contains(clean) { return clean }
    var n = 2
    while existing.contains("\(clean)-\(n)") { n += 1 }
    return "\(clean)-\(n)"
}

private func parseHeaderLines(_ raw: String) -> [String: String]? {
    var map: [String: String] = [:]
    for line in raw.components(separatedBy: .newlines) {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if trimmed.isEmpty || trimmed.hasPrefix("#") { continue }
        guard let idx = trimmed.firstIndex(of: ":") else { continue }
        let k = String(trimmed[..<idx]).trimmingCharacters(in: .whitespaces)
        let v = String(trimmed[trimmed.index(after: idx)...]).trimmingCharacters(in: .whitespaces)
        if !k.isEmpty { map[k] = v }
    }
    return map.isEmpty ? nil : map
}

private func formatHeaderLines(_ map: [String: String]?) -> String {
    guard let map, !map.isEmpty else { return "" }
    return map.keys.sorted().map { "\($0): \(map[$0] ?? "")" }.joined(separator: "\n")
}

private func parseBodyLines(_ raw: String) -> [String: AnyCodable]? {
    var map: [String: AnyCodable] = [:]
    for line in raw.components(separatedBy: .newlines) {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if trimmed.isEmpty || trimmed.hasPrefix("#") { continue }
        guard let idx = trimmed.firstIndex(of: "=") else { continue }
        let k = String(trimmed[..<idx]).trimmingCharacters(in: .whitespaces)
        let v = String(trimmed[trimmed.index(after: idx)...]).trimmingCharacters(in: .whitespaces)
        if !k.isEmpty { map[k] = AnyCodable(v) }
    }
    return map.isEmpty ? nil : map
}

private func formatBodyLines(_ map: [String: AnyCodable]?) -> String {
    guard let map, !map.isEmpty else { return "" }
    return map.keys.sorted().map { "\($0)=\(map[$0]?.stringValue ?? "")" }.joined(separator: "\n")
}

private func keyPlaceholder(for preset: ProviderPreset) -> String {
    switch preset.id {
    case "anthropic": return "sk-ant-..."
    case "aistudio": return "AIza..."
    case "vertex": return "AQ...."
    case "openrouter": return "sk-or-..."
    case "groq": return "gsk_..."
    case "nvidia": return "nvapi-..."
    case "cloudflare": return "cf_..."
    case "fal": return "key_id:key_secret"
    case "kie": return "kie_..."
    case "replicate": return "r8_..."
    case "opencode", "opencode_go": return "oc_sk_..."
    default: return "sk-..."
    }
}

// MARK: - Add Upstream 2-Column Split Drawer (matching `02b_add_provider_modal.png`)

private struct AddProviderDrawerContent: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    let existingNames: Set<String>
    let onDirtyChange: (Bool) -> Void
    let onCancel: () -> Void
    let onSave: (ProviderRecord, Bool) async -> String?

    @State private var selectedPreset: ProviderPreset
    @State private var slug: String
    @State private var label: String
    @State private var protocolType: String
    @State private var baseURL: String
    @State private var cfAccountID: String = ""
    @State private var vertexAuthMode: String = "api_key"
    @State private var vertexProjectID: String = ""
    @State private var vertexLocation: String = "us-central1"
    @State private var credentialsJSON: String = ""
    @State private var localADCInfo: LocalGCPADCInfo? = nil
    @State private var importingADC = false
    @State private var apiKey: String = ""
    @State private var revealKey = false
    @State private var editEndpoint = false

    @State private var models: [String] = []
    @State private var modelStatus: [String: ModelHealth] = [:]
    @State private var modelSearch = ""
    @State private var newModelInput = ""
    @State private var showAllDraftModels = false
    @State private var textViewMode = false
    @State private var modelsText = ""
    @State private var fetchingModels = false
    @State private var testingModels = false
    @State private var testProgressText = ""

    @State private var enableProvider = true
    @State private var providerTier: Int = 0 // 0=Auto, 1=Free, 2=Paid
    @State private var errorText: String? = nil
    @State private var saving = false

    private var mainPresets: [ProviderPreset] { ProviderPreset.all.filter { $0.id != "custom" } }
    private var customPreset: ProviderPreset { ProviderPreset.all.first { $0.id == "custom" }! }

    init(
        initialPreset: ProviderPreset?,
        templateProvider: ProviderRecord?,
        existingNames: Set<String>,
        onDirtyChange: @escaping (Bool) -> Void,
        onCancel: @escaping () -> Void,
        onSave: @escaping (ProviderRecord, Bool) async -> String?
    ) {
        self.existingNames = existingNames
        self.onDirtyChange = onDirtyChange
        self.onCancel = onCancel
        self.onSave = onSave

        let preset = initialPreset ?? ProviderPreset.all.first!
        _selectedPreset = State(initialValue: preset)
        let baseSlug = templateProvider.map { "\($0.name)-2" } ?? preset.defaultSlug
        _slug = State(initialValue: uniqueSlug(base: baseSlug, existing: existingNames))
        _label = State(initialValue: "")
        _protocolType = State(initialValue: templateProvider?.type ?? preset.protocolType)
        _baseURL = State(initialValue: templateProvider?.baseURL ?? preset.baseURL)
        _vertexProjectID = State(initialValue: templateProvider?.projectID ?? "")
        _vertexLocation = State(initialValue: templateProvider?.location ?? "us-central1")
        _models = State(initialValue: templateProvider?.models ?? [])
        _modelsText = State(initialValue: (templateProvider?.models ?? []).joined(separator: "\n"))
    }

    private var tierLabel: String {
        switch providerTier {
        case 1: return "Free"
        case 2: return "Paid"
        default: return "Auto"
        }
    }

    private var tierColor: Color {
        switch providerTier {
        case 1: return LapwingTheme.emerald
        case 2: return LapwingTheme.amber
        default: return LapwingTheme.violet500
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            // Top header
            HStack(spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme))
                        .frame(width: 34, height: 34)
                    Image(systemName: "plus")
                        .font(.system(size: 15, weight: .bold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(model.t("providers.modal_add_title", fallback: "Add Upstream Provider"))
                        .font(.system(size: 15, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text(model.t("providers.modal_add_subtitle", fallback: "Connect a new model provider and add it to local routing"))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                }
                Spacer()
                Button { onCancel() } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .padding(6)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 14)

            Divider().background(LapwingTheme.border(scheme))

            // 2-Column split body
            HStack(spacing: 0) {
                presetSidebar
                    .frame(width: 192)
                Rectangle().fill(LapwingTheme.border(scheme)).frame(width: 1)
                rightFormPane
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }

            Divider().background(LapwingTheme.border(scheme))

            // Footer
            HStack(spacing: 12) {
                HStack(spacing: 8) {
                    LapwingSwitch(isOn: $enableProvider, activeColor: LapwingTheme.emerald)
                    Text(model.t("providers.modal_enable_on", fallback: "Enable provider"))
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                }

                Rectangle()
                    .fill(LapwingTheme.border(scheme))
                    .frame(width: 1, height: 18)

                Button {
                    providerTier = (providerTier + 1) % 3
                    onDirtyChange(true)
                } label: {
                    HStack(spacing: 6) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 4).fill(tierColor).frame(width: 13, height: 13)
                            Rectangle().fill(Color.white).frame(width: 6, height: 1.5)
                        }
                        Text("\(model.t("providers.provider_free_label", fallback: "Provider tier")): \(tierLabel)")
                            .font(.system(size: 11.5, weight: .medium))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.surface(scheme)))
                }
                .buttonStyle(.plain)
                .help("Click to cycle Auto / Free / Paid")

                Spacer()

                Button(model.t("common.cancel", fallback: "Cancel")) { onCancel() }
                    .buttonStyle(SecondaryGhostButtonStyle())

                Button {
                    Task { await commitSave() }
                } label: {
                    HStack(spacing: 5) {
                        if saving { ProgressView().controlSize(.mini).scaleEffect(0.8) }
                        else { Image(systemName: "checkmark").font(.system(size: 11, weight: .bold)) }
                        Text(saving ? model.t("common.saving", fallback: "Saving…") : model.t("providers.modal_save_add", fallback: "Save"))
                    }
                }
                .buttonStyle(PrimaryVioletButtonStyle())
                .disabled(saving || slug.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
            .background(LapwingTheme.surface(scheme).opacity(0.65))
        }
    }

    private var presetSidebar: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Image(systemName: "sparkles")
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                    Text(model.t("providers.modal_sidebar_presets", fallback: "PRESETS").uppercased())
                        .font(.system(size: 10.5, weight: .bold))
                        .tracking(0.6)
                        .foregroundStyle(LapwingTheme.text500(scheme))
                }
                .padding(.horizontal, 12)
                .padding(.top, 12)
                .padding(.bottom, 6)

                ForEach(mainPresets) { preset in
                    presetRow(preset)
                }

                Divider()
                    .background(LapwingTheme.borderSubtle(scheme))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)

                presetRow(customPreset, iconOverride: "slider.horizontal.3")
            }
            .padding(.horizontal, 8)
            .padding(.bottom, 12)
        }
        .background(LapwingTheme.surface(scheme).opacity(0.45))
    }

    private func presetRow(_ preset: ProviderPreset, iconOverride: String? = nil) -> some View {
        let active = selectedPreset.id == preset.id
        return Button {
            selectPreset(preset)
        } label: {
            HStack(spacing: 9) {
                if let iconOverride {
                    Image(systemName: iconOverride)
                        .font(.system(size: 13))
                        .foregroundStyle(active ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.text400(scheme))
                        .frame(width: 18, height: 18)
                } else {
                    ProviderGlyph(name: preset.label, type: preset.id, size: 18)
                }
                Text(preset.label)
                    .font(.system(size: 12, weight: active ? .semibold : .medium))
                    .foregroundStyle(active ? LapwingTheme.activeNavFG(scheme) : LapwingTheme.text700(scheme))
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 9, style: .continuous)
                    .fill(active ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : Color.clear)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 9, style: .continuous)
                    .strokeBorder(active ? LapwingTheme.tint200(LapwingTheme.violet500, scheme) : Color.clear, lineWidth: 1)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func selectPreset(_ preset: ProviderPreset) {
        selectedPreset = preset
        slug = uniqueSlug(base: preset.defaultSlug, existing: existingNames)
        protocolType = preset.protocolType
        baseURL = preset.baseURL
        cfAccountID = ""
        editEndpoint = preset.id == "custom"
        errorText = nil
        onDirtyChange(true)
    }

    private var rightFormPane: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let errorText {
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.circle.fill").foregroundStyle(LapwingTheme.rose)
                        Text(errorText)
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                        Spacer()
                    }
                    .padding(10)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.tint200(LapwingTheme.rose, scheme), lineWidth: 1))
                }

                // Compact preset summary bar with Edit toggle
                summaryCard

                // Provider ID & Alias
                HStack(alignment: .top, spacing: 12) {
                    VStack(alignment: .leading, spacing: 5) {
                        HStack(spacing: 2) {
                            Text(model.t("providers.modal_id_label", fallback: "Provider ID"))
                                .font(.system(size: 11.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                            Text("*")
                                .font(.system(size: 11.5, weight: .bold))
                                .foregroundStyle(LapwingTheme.rose)
                        }
                        TextField("deepseek", text: $slug)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12.5, design: .monospaced))
                            .padding(.horizontal, 11)
                            .padding(.vertical, 8)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            .onChange(of: slug) { _, _ in onDirtyChange(true) }
                        Text(model.t("providers.modal_id_multi_hint", fallback: "Use distinct IDs for multiple accounts (e.g. gcp-1, gcp-2)"))
                            .font(.system(size: 10))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                    .frame(maxWidth: .infinity)

                    VStack(alignment: .leading, spacing: 5) {
                        Text(model.t("providers.modal_label_title", fallback: "Account Label / Alias (Optional)"))
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        TextField(model.t("providers.modal_label_placeholder", fallback: "e.g. Work Service Account / Personal Key"), text: $label)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12.5))
                            .padding(.horizontal, 11)
                            .padding(.vertical, 8)
                            .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            .onChange(of: label) { _, _ in onDirtyChange(true) }
                        Text(model.t("providers.modal_label_hint", fallback: "Helps distinguish multiple accounts under the same provider type"))
                            .font(.system(size: 10))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                    .frame(maxWidth: .infinity)
                }

                // API Key / Vertex Credentials
                apiKeySection

                // Models section
                modelsSection
            }
            .padding(20)
        }
    }

    private var summaryCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                ProviderGlyph(name: selectedPreset.label, type: selectedPreset.id, size: 28)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 7) {
                        Text(selectedPreset.label)
                            .font(.system(size: 13, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        Text(LapwingTheme.protocolDisplayName(protocolType))
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.slate100(scheme)))
                    }
                    Text(baseURL.isEmpty ? "Enter custom endpoint URL" : baseURL)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .lineLimit(1)
                }
                Spacer()
                Button(editEndpoint ? model.t("providers.modal_collapse_connection", fallback: "Done") : model.t("providers.modal_edit_connection", fallback: "Edit")) {
                    withAnimation(.easeInOut(duration: 0.15)) { editEndpoint.toggle() }
                }
                .buttonStyle(.plain)
                .font(.system(size: 11.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
            }

            if editEndpoint || isVertexType(protocolType) || selectedPreset.id == "cloudflare" {
                Divider().background(LapwingTheme.borderSubtle(scheme))
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(model.t("providers.modal_type_label", fallback: "Protocol"))
                                .font(.system(size: 10.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text500(scheme))
                            Picker("", selection: $protocolType) {
                                ForEach(allProtocolOptions, id: \.self) { opt in
                                    Text(LapwingTheme.protocolDisplayName(opt)).tag(opt)
                                }
                            }
                            .labelsHidden()
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .frame(width: 190)

                        VStack(alignment: .leading, spacing: 4) {
                            Text(model.t("providers.modal_base_url_label", fallback: "Base URL"))
                                .font(.system(size: 10.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text500(scheme))
                            TextField("https://api.example.com/v1", text: $baseURL)
                                .textFieldStyle(.plain)
                                .font(.system(size: 11.5, design: .monospaced))
                                .padding(.horizontal, 9)
                                .padding(.vertical, 6)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                .onChange(of: baseURL) { _, _ in onDirtyChange(true) }
                        }
                        .frame(maxWidth: .infinity)
                    }

                    if selectedPreset.id == "cloudflare" || baseURL.lowercased().contains("cloudflare.com") {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(model.t("providers.cf_account_id_label", fallback: "Cloudflare Account ID"))
                                .font(.system(size: 10.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text500(scheme))
                            TextField("32-character account ID", text: $cfAccountID)
                                .textFieldStyle(.plain)
                                .font(.system(size: 11.5, design: .monospaced))
                                .padding(.horizontal, 9)
                                .padding(.vertical, 6)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                .onChange(of: cfAccountID) { _, val in
                                    let trimmed = val.trimmingCharacters(in: .whitespaces)
                                    let id = trimmed.isEmpty ? "{account_id}" : trimmed
                                    baseURL = "https://api.cloudflare.com/client/v4/accounts/\(id)/ai/v1"
                                    onDirtyChange(true)
                                }
                        }
                    }

                    if isVertexType(protocolType) {
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(model.t("providers.auth_type_label", fallback: "Auth Mode"))
                                    .font(.system(size: 10.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                Picker("", selection: $vertexAuthMode) {
                                    Text(model.t("providers.auth_type_api_key", fallback: "API Key")).tag("api_key")
                                    Text(model.t("providers.auth_type_credentials_json", fallback: "Service Account JSON")).tag("credentials_json")
                                }
                                .labelsHidden()
                            }
                            .frame(width: 170)

                            VStack(alignment: .leading, spacing: 4) {
                                Text(model.t("providers.project_id_label", fallback: "GCP Project ID"))
                                    .font(.system(size: 10.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                TextField("my-gcp-project", text: $vertexProjectID)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 6)
                                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            }

                            VStack(alignment: .leading, spacing: 4) {
                                Text(model.t("providers.location_label", fallback: "Location"))
                                    .font(.system(size: 10.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                TextField("us-central1", text: $vertexLocation)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 6)
                                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            }
                            .frame(width: 120)
                        }
                    }
                }
            }
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.65)))
        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    private var apiKeySection: some View {
        VStack(alignment: .leading, spacing: 5) {
            if isVertexType(protocolType) && vertexAuthMode == "credentials_json" {
                if let adc = localADCInfo, adc.found {
                    HStack(spacing: 10) {
                        Image(systemName: "checkmark.shield.fill")
                            .font(.system(size: 13))
                            .foregroundStyle(LapwingTheme.emerald)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Local gcloud ADC detected\(adc.projectID.map { " · \($0)" } ?? "")")
                                .font(.system(size: 11.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                            if let p = adc.displayPath ?? adc.clientEmail, !p.isEmpty {
                                Text(p)
                                    .font(.system(size: 10.5, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    .lineLimit(1)
                            }
                        }
                        Spacer()
                        Button(importingADC ? model.t("common.loading", fallback: "Importing…") : model.t("providers.local_adc_use_btn", fallback: "Use local ADC")) {
                            Task {
                                importingADC = true
                                defer { importingADC = false }
                                if let imported = try? await model.admin.importLocalGCPADC() {
                                    credentialsJSON = imported.credentialsJSON
                                    if let pid = imported.projectID, !pid.isEmpty { vertexProjectID = pid }
                                    onDirtyChange(true)
                                }
                            }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .disabled(importingADC)
                    }
                    .padding(10)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.tint50(LapwingTheme.emerald, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.emerald.opacity(0.35), lineWidth: 1))
                }
                HStack {
                    Text("GCP Service Account JSON")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                    Spacer()
                    Text("Stored strictly in SQLite (0600)")
                        .font(.system(size: 10))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }
                TextEditor(text: $credentialsJSON)
                    .font(.system(size: 11, design: .monospaced))
                    .frame(height: 86)
                    .padding(6)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    .onChange(of: credentialsJSON) { _, _ in onDirtyChange(true) }
                    .onAppear {
                        if localADCInfo == nil {
                            Task { localADCInfo = try? await model.admin.discoverLocalGCPADC() }
                        }
                    }
            } else {
                HStack {
                    Text(model.t("providers.modal_api_key_label", fallback: "API Key"))
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                    Spacer()
                    Image(systemName: "key")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }
                HStack(spacing: 8) {
                    Group {
                        if revealKey {
                            TextField("\(keyPlaceholder(for: selectedPreset)) · Optional — leave empty if your endpoint needs no key", text: $apiKey)
                        } else {
                            SecureField("\(keyPlaceholder(for: selectedPreset)) · Optional — leave empty if your endpoint needs no key", text: $apiKey)
                        }
                    }
                    .textFieldStyle(.plain)
                    .font(.system(size: 12, design: .monospaced))
                    .onChange(of: apiKey) { _, _ in onDirtyChange(true) }

                    Button {
                        revealKey.toggle()
                    } label: {
                        Image(systemName: revealKey ? "eye.slash" : "eye")
                            .font(.system(size: 12.5))
                            .foregroundStyle(LapwingTheme.text400(scheme))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8.5)
                .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.violet500.opacity(0.65), lineWidth: 1.25))
            }
        }
    }

    private var modelsSection: some View {
        let filtered = models.filter {
            let q = modelSearch.trimmingCharacters(in: .whitespaces).lowercased()
            return q.isEmpty || $0.lowercased().contains(q)
        }

        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(model.t("providers.col_models_count", fallback: "Models"))
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text("\(models.count)")
                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.text500(scheme))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1.5)
                    .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.slate100(scheme)))
                Button(textViewMode ? model.t("providers.modal_switch_pills", fallback: "List view") : model.t("providers.modal_switch_text", fallback: "Text view")) {
                    if textViewMode {
                        models = modelsText.components(separatedBy: .newlines).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
                    } else {
                        modelsText = models.joined(separator: "\n")
                    }
                    textViewMode.toggle()
                }
                .buttonStyle(.plain)
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                Spacer()
                if !testProgressText.isEmpty {
                    Text(testProgressText)
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }
            }

            HStack(spacing: 8) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                    TextField(model.t("providers.search_model_short", fallback: "Search models..."), text: $modelSearch)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12))
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6.5)
                .frame(maxWidth: .infinity)
                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                Button {
                    Task { await fetchUpstreamModels() }
                } label: {
                    HStack(spacing: 5) {
                        if fetchingModels { ProgressView().controlSize(.mini).scaleEffect(0.75) }
                        else { Image(systemName: "arrow.triangle.2.circlepath").font(.system(size: 11)) }
                        Text(model.t("providers.btn_fetch_models_now", fallback: "Fetch model list"))
                    }
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                .disabled(fetchingModels)
                .fixedSize()

                Button {
                    Task { await testAllDraftModels() }
                } label: {
                    HStack(spacing: 5) {
                        if testingModels { ProgressView().controlSize(.mini).scaleEffect(0.75) }
                        else { Image(systemName: "bolt.fill").font(.system(size: 11)) }
                        Text(model.t("providers.btn_batch_probe", fallback: "Test all models"))
                    }
                }
                .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.violet500))
                .disabled(testingModels || models.isEmpty)
                .fixedSize()
            }

            if textViewMode {
                TextEditor(text: $modelsText)
                    .font(.system(size: 11.5, design: .monospaced))
                    .frame(height: 150)
                    .padding(6)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    .onChange(of: modelsText) { _, val in
                        models = val.components(separatedBy: .newlines).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
                        onDirtyChange(true)
                    }
            } else if models.isEmpty {
                VStack(spacing: 12) {
                    Text(model.t("providers.modal_models_empty", fallback: "Enter your API key and click \"Fetch model list\", or type a model ID below and press Enter"))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .multilineTextAlignment(.center)

                    TextField(model.t("providers.modal_add_model_placeholder", fallback: "+ Enter to add"), text: $newModelInput)
                        .textFieldStyle(.plain)
                        .font(.system(size: 11.5, design: .monospaced))
                        .multilineTextAlignment(.center)
                        .frame(width: 190)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme).opacity(0.6)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4])))
                        .onSubmit { addInlineModel() }
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 26)
                .padding(.horizontal, 18)
                .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.35)))
                .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(LapwingTheme.border(scheme), style: StrokeStyle(lineWidth: 1, dash: [4])))
            } else {
                let shown = showAllDraftModels ? filtered : Array(filtered.prefix(60))
                VStack(spacing: 0) {
                    ForEach(shown, id: \.self) { m in
                        HStack(spacing: 8) {
                            Text(m)
                                .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .lineLimit(1)
                            if let score = model.modelScores[m] {
                                ModelScoreBadgeView(entry: score)
                            }
                            Spacer()
                            if let st = modelStatus[m] {
                                StatusPill(
                                    text: st.available ? (st.latencyMS.map { "\($0)ms" } ?? "OK") : "Failed",
                                    color: st.available ? LapwingTheme.emerald : LapwingTheme.rose
                                )
                            }
                            Button {
                                models.removeAll { $0 == m }
                                onDirtyChange(true)
                            } label: {
                                Image(systemName: "xmark")
                                    .font(.system(size: 10, weight: .bold))
                                    .foregroundStyle(LapwingTheme.text400(scheme))
                            }
                            .buttonStyle(.plain)
                        }
                        .padding(.horizontal, 11)
                        .padding(.vertical, 7)
                        Divider().background(LapwingTheme.borderSubtle(scheme))
                    }

                    if !showAllDraftModels && filtered.count > 60 {
                        Button {
                            showAllDraftModels = true
                        } label: {
                            Text(
                                model.t("providers.btn_show_all_models", fallback: "Show all ({{count}})")
                                    .replacingOccurrences(of: "{{count}}", with: "\(filtered.count)")
                            )
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 7)
                        }
                        .buttonStyle(.plain)
                        Divider().background(LapwingTheme.borderSubtle(scheme))
                    }

                    HStack(spacing: 8) {
                        Image(systemName: "plus").font(.system(size: 10.5)).foregroundStyle(LapwingTheme.text400(scheme))
                        TextField("Add model ID and press Enter", text: $newModelInput)
                            .textFieldStyle(.plain)
                            .font(.system(size: 11.5, design: .monospaced))
                            .onSubmit { addInlineModel() }
                    }
                    .padding(.horizontal, 11)
                    .padding(.vertical, 7)
                }
                .background(RoundedRectangle(cornerRadius: 12).fill(LapwingTheme.surface(scheme).opacity(0.45)))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
            }
        }
    }

    private func addInlineModel() {
        let parts = newModelInput.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        guard !parts.isEmpty else { return }
        for part in parts where !models.contains(part) {
            models.append(part)
        }
        newModelInput = ""
        modelsText = models.joined(separator: "\n")
        onDirtyChange(true)
    }

    private func buildDraftRecord() -> ProviderRecord {
        let freeVal: Bool? = providerTier == 1 ? true : (providerTier == 2 ? false : nil)
        return ProviderRecord(
            name: slug.trimmingCharacters(in: .whitespaces),
            label: label.trimmingCharacters(in: .whitespaces).isEmpty ? nil : label.trimmingCharacters(in: .whitespaces),
            type: protocolType,
            source: isLocalEndpoint(baseURL) ? "local" : "manual",
            authType: isVertexType(protocolType) ? vertexAuthMode : "api_key",
            baseURL: baseURL.trimmingCharacters(in: .whitespaces),
            projectID: isVertexType(protocolType) && !vertexProjectID.isEmpty ? vertexProjectID : nil,
            location: isVertexType(protocolType) && !vertexLocation.isEmpty ? vertexLocation : nil,
            apiKey: apiKey.trimmingCharacters(in: .whitespaces),
            credentialsJSON: isVertexType(protocolType) && vertexAuthMode == "credentials_json" && !credentialsJSON.isEmpty ? credentialsJSON : nil,
            models: models,
            modelStatus: modelStatus.isEmpty ? nil : modelStatus,
            free: freeVal
        )
    }

    private func fetchUpstreamModels() async {
        fetchingModels = true
        errorText = nil
        defer { fetchingModels = false }
        do {
            let res = try await model.admin.fetchModels(provider: buildDraftRecord())
            if let list = res.models, !list.isEmpty {
                models = list
                modelsText = list.joined(separator: "\n")
                onDirtyChange(true)
                model.statusMessage = "Fetched \(list.count) model(s)"
            } else {
                errorText = "No models returned by upstream."
            }
        } catch {
            errorText = error.localizedDescription
        }
    }

    private func testAllDraftModels() async {
        let trimmedSlug = slug.trimmingCharacters(in: .whitespaces)
        let exists = (model.config?.config.providers ?? []).contains { $0.name.lowercased() == trimmedSlug.lowercased() }
        guard exists else {
            errorText = nil
            testProgressText = model.t("providers.save_before_test_models", fallback: "Save this provider first to test its models.")
            return
        }
        testingModels = true
        defer { testingModels = false }
        let targets = models
        var done = 0
        var okCount = 0
        for m in targets {
            testProgressText = "Testing \(done + 1)/\(targets.count)…"
            if let res = try? await model.admin.testModel(provider: trimmedSlug, model: m) {
                let ok = res.status == "healthy" && (res.error ?? "").isEmpty
                if ok { okCount += 1 }
                modelStatus[m] = ModelHealth(
                    available: ok,
                    disabled: modelStatus[m]?.disabled,
                    latencyMS: res.latencyMS,
                    error: res.error,
                    updatedAt: res.updatedAt
                )
            }
            done += 1
        }
        testProgressText = "Tested \(done)/\(targets.count) (\(okCount) OK)"
        onDirtyChange(true)
        await model.fetchConfig()
        await model.fetchRoutes()
    }

    private func commitSave() async {
        let trimmedSlug = slug.trimmingCharacters(in: .whitespaces)
        guard !trimmedSlug.isEmpty else {
            errorText = "Provider ID is required."
            return
        }
        saving = true
        errorText = nil
        defer { saving = false }
        if let err = await onSave(buildDraftRecord(), enableProvider) {
            errorText = err
        }
    }
}

// MARK: - Provider Detail Drawer (width: 672)

private struct ProviderDetailDrawerContent: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    let provider: ProviderRecord
    let isEnabled: Bool
    let onDirtyChange: (Bool) -> Void
    let onClose: () -> Void
    let onSave: (ProviderRecord) async -> String?
    let onRequestDelete: () -> Void
    let onDuplicate: () -> Void

    @State private var tab: ProvidersView.DetailTab
    @State private var editExpanded: Bool

    // Edit form state
    @State private var label: String
    @State private var protocolType: String
    @State private var baseURL: String
    @State private var apiKey: String
    @State private var revealKey = false
    @State private var keyRevealedValue: String? = nil
    @State private var vertexAuthMode: String
    @State private var vertexProjectID: String
    @State private var vertexLocation: String
    @State private var credentialsJSON: String
    @State private var providerTier: Int // 0 Auto, 1 Free, 2 Paid
    @State private var apiKeyExpiresAt: String
    @State private var paygAmount: String
    @State private var monthlyAmount: String
    @State private var quotaMode: String
    @State private var rpm: String
    @State private var rpd: String
    @State private var tpm: String
    @State private var tpd: String
    @State private var headersText: String
    @State private var bodyText: String
    @State private var savingConfig = false
    @State private var configError: String? = nil

    // Models table state
    private enum ModelFilter: String, CaseIterable, Identifiable {
        case all, selected, free, paid, multimodal, special
        var id: String { rawValue }
        var localizedKey: String {
            switch self {
            case .all: return "providers.filter_all"
            case .selected: return "providers.filter_selected"
            case .free: return "providers.modal_model_tier_free"
            case .paid: return "providers.modal_model_tier_paid"
            case .multimodal: return "providers.filter_multimodal_short"
            case .special: return "providers.filter_special_short"
            }
        }
        var title: String {
            switch self {
            case .all: return "All"
            case .selected: return "Selected"
            case .free: return "Free"
            case .paid: return "Paid"
            case .multimodal: return "Multimodal"
            case .special: return "Special"
            }
        }
    }

    @State private var models: [String]
    @State private var modelStatus: [String: ModelHealth]
    @State private var modelContext: [String: Int]
    @State private var editingContextModel: String? = nil
    @State private var modelSearch = ""
    @State private var modelFilter: ModelFilter = .all
    @State private var showAllDetailModels = false
    @State private var newModelInput = ""
    @State private var expandedErrorModel: String? = nil
    @State private var fetchingModels = false
    @State private var testingModels = false
    @State private var stopTesting = false
    @State private var testedCount = 0
    @State private var totalToTest = 0

    // Logs state
    @State private var providerLogs: [RequestMetric] = []
    @State private var loadingLogs = false
    @StateObject private var logsColumnStore = TableColumnStore(tableID: "provider_logs")
    @StateObject private var logsRowStreamer = TableRowStreamer(viewportCap: 24, stepDelayMs: 12)
    @StateObject private var modelsRowStreamer = TableRowStreamer(viewportCap: 28, stepDelayMs: 10)

    private var logColumns: [TableColumnSpec] {
        [
            TableColumnSpec(id: "time", title: model.t("providers.logs_th_time", fallback: "Time"), defaultWidth: 68, minWidth: 50, maxWidth: 160),
            TableColumnSpec(id: "model", title: model.t("providers.logs_th_model", fallback: "Model"), defaultWidth: 190, minWidth: 110, maxWidth: 520, hideable: false),
            TableColumnSpec(id: "status", title: model.t("providers.logs_th_status", fallback: "Status"), defaultWidth: 64, minWidth: 50, maxWidth: 140),
            TableColumnSpec(id: "tokens", title: model.t("providers.logs_th_tokens", fallback: "Tokens"), defaultWidth: 68, minWidth: 52, maxWidth: 160),
            TableColumnSpec(id: "latency", title: model.t("providers.logs_th_latency", fallback: "Latency"), defaultWidth: 68, minWidth: 52, maxWidth: 160),
            TableColumnSpec(id: "error", title: model.t("common.error", fallback: "Error"), defaultWidth: 130, minWidth: 64, maxWidth: 420),
        ]
    }

    private func plCol(_ id: String, in cols: [TableColumnSpec]) -> TableColumnSpec {
        cols.first(where: { $0.id == id }) ?? cols[0]
    }

    init(
        provider: ProviderRecord,
        isEnabled: Bool,
        initialTab: ProvidersView.DetailTab,
        startInEdit: Bool,
        onDirtyChange: @escaping (Bool) -> Void,
        onClose: @escaping () -> Void,
        onSave: @escaping (ProviderRecord) async -> String?,
        onRequestDelete: @escaping () -> Void,
        onDuplicate: @escaping () -> Void
    ) {
        self.provider = provider
        self.isEnabled = isEnabled
        self.onDirtyChange = onDirtyChange
        self.onClose = onClose
        self.onSave = onSave
        self.onRequestDelete = onRequestDelete
        self.onDuplicate = onDuplicate

        _tab = State(initialValue: initialTab)
        _editExpanded = State(initialValue: startInEdit)
        _label = State(initialValue: provider.label ?? "")
        _protocolType = State(initialValue: provider.type ?? "openai_compatible")
        _baseURL = State(initialValue: provider.baseURL ?? "")
        _apiKey = State(initialValue: provider.apiKey ?? "")
        _vertexAuthMode = State(initialValue: provider.authType ?? "api_key")
        _vertexProjectID = State(initialValue: provider.projectID ?? "")
        _vertexLocation = State(initialValue: provider.location ?? "us-central1")
        _credentialsJSON = State(initialValue: provider.credentialsJSON ?? "")
        _providerTier = State(initialValue: provider.free == true ? 1 : (provider.free == false ? 2 : 0))
        _apiKeyExpiresAt = State(initialValue: provider.apiKeyExpiresAt ?? "")
        _paygAmount = State(initialValue: provider.paygAmount.map { String($0) } ?? "")
        _monthlyAmount = State(initialValue: provider.monthlyAmount.map { String($0) } ?? "")
        _quotaMode = State(initialValue: provider.quotaMode ?? "provider")
        _rpm = State(initialValue: provider.quotaSpec?.rpm.map(String.init) ?? "")
        _rpd = State(initialValue: provider.quotaSpec?.rpd.map(String.init) ?? "")
        _tpm = State(initialValue: provider.quotaSpec?.tpm.map(String.init) ?? "")
        _tpd = State(initialValue: provider.quotaSpec?.tpd.map(String.init) ?? "")
        _headersText = State(initialValue: formatHeaderLines(provider.customHeaders))
        _bodyText = State(initialValue: formatBodyLines(provider.customBody))
        _models = State(initialValue: provider.models ?? [])
        _modelStatus = State(initialValue: provider.modelStatus ?? [:])
        _modelContext = State(initialValue: provider.modelContext ?? [:])
    }

    var body: some View {
        VStack(spacing: 0) {
            // Drawer Header
            HStack(spacing: 11) {
                ProviderGlyph(name: provider.label ?? provider.name, type: provider.type, size: 32)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 7) {
                        Text(provider.label?.isEmpty == false ? provider.label! : provider.name)
                            .font(.system(size: 15, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                        Text(provider.name)
                            .font(.system(size: 10.5, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text500(scheme))
                            .padding(.horizontal, 6).padding(.vertical, 2)
                            .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.slate100(scheme)))
                        StatusPill(text: isEnabled ? model.t("providers.status_enabled", fallback: "Enabled") : model.t("providers.status_disabled", fallback: "Disabled"), color: isEnabled ? LapwingTheme.emerald : LapwingTheme.text400(scheme), dot: true)
                    }
                    Text(provider.baseURL ?? "—")
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .lineLimit(1)
                }
                Spacer()
                Button { onDuplicate() } label: {
                    Image(systemName: "plus.square.on.square")
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .padding(6)
                }
                .buttonStyle(.plain)
                .help(model.t("providers.menu_add_same_type", fallback: "Add account of same type"))
                Button { onClose() } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .padding(6)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 14)

            // Tabs
            HStack(spacing: 16) {
                tabButton(.overview, model.t("providers.tab_overview", fallback: "Overview"), icon: "info.circle")
                tabButton(.logs, model.t("providers.tab_logs", fallback: "Logs"), icon: "doc.text")
                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.bottom, 1)
            .overlay(alignment: .bottom) {
                Rectangle().fill(LapwingTheme.border(scheme)).frame(height: 1)
            }

            if tab == .overview {
                overviewTabContent
            } else {
                logsTabContent
            }
        }
        .onChange(of: tab) { _, newTab in
            if newTab == .logs { Task { await loadProviderLogs() } }
        }
        .onAppear {
            if tab == .logs { Task { await loadProviderLogs() } }
        }
    }

    private func tabButton(_ target: ProvidersView.DetailTab, _ title: String, icon: String) -> some View {
        let active = tab == target
        return Button {
            tab = target
        } label: {
            HStack(spacing: 5) {
                Image(systemName: icon).font(.system(size: 11.5))
                Text(title).font(.system(size: 12.5, weight: active ? .semibold : .medium))
            }
            .foregroundStyle(active ? LapwingTheme.labelColor(LapwingTheme.violet500, scheme) : LapwingTheme.text500(scheme))
            .padding(.vertical, 10)
            .overlay(alignment: .bottom) {
                if active {
                    Rectangle().fill(LapwingTheme.violet500).frame(height: 2)
                }
            }
        }
        .buttonStyle(.plain)
    }

    private var overviewTabContent: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                connectionSummaryCard
                quotaUsagePills
                if editExpanded {
                    editConfigForm
                }
                modelsTableCard
            }
            .padding(20)
        }
    }

    private var connectionSummaryCard: some View {
        LapwingCard(padding: 14, cornerRadius: 12, fillColor: LapwingTheme.surface(scheme).opacity(0.6)) {
            HStack(spacing: 16) {
                summaryItem(model.t("providers.lbl_wire_protocol", fallback: "Protocol"), LapwingTheme.protocolDisplayName(provider.type))
                summaryItem("Key", (provider.apiKey ?? "").isEmpty ? "None" : model.t("providers.badge_credentials_configured", fallback: "Configured"))
                summaryItem(model.t("providers.provider_free_label", fallback: "Tier"), provider.free == true ? model.t("providers.modal_model_tier_free", fallback: "Free") : (provider.free == false ? model.t("providers.modal_model_tier_paid", fallback: "Paid") : model.t("providers.model_free_auto", fallback: "Auto")))
                summaryItem(model.t("providers.col_models_count", fallback: "Models"), "\(models.count)")
                Spacer()
                Button(editExpanded ? model.t("common.close", fallback: "Close editor") : model.t("providers.btn_edit_config", fallback: "Edit config")) {
                    withAnimation(.easeInOut(duration: 0.15)) { editExpanded.toggle() }
                }
                .buttonStyle(SecondaryGhostButtonStyle())
            }
        }
    }

    private func summaryItem(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(.system(size: 10)).foregroundStyle(LapwingTheme.text400(scheme))
            Text(value).font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.text900(scheme))
        }
    }

    @ViewBuilder
    private var quotaUsagePills: some View {
        let usages = (model.stats?.quotaUsage ?? []).filter { $0.provider == provider.name }
        if !usages.isEmpty {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(usages) { u in
                        HStack(spacing: 6) {
                            Text(u.model ?? "Provider").font(.system(size: 10.5, weight: .semibold))
                            if let lim = u.rpmLimit, lim > 0 {
                                Text("RPM \(u.rpmUsed ?? 0)/\(lim)").font(.system(size: 10, design: .monospaced))
                            }
                            if let lim = u.rpdLimit, lim > 0 {
                                Text("RPD \(u.rpdUsed ?? 0)/\(lim)").font(.system(size: 10, design: .monospaced))
                            }
                        }
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .padding(.horizontal, 9).padding(.vertical, 4)
                        .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                    }
                }
            }
        }
    }

    private var editConfigForm: some View {
        LapwingCard(padding: 14, cornerRadius: 12) {
            VStack(alignment: .leading, spacing: 12) {
                Text(model.t("providers.drawer_edit_config_title", fallback: "Edit Configuration"))
                    .font(.system(size: 13, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))

                if let configError {
                    Text(configError)
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                        .padding(8)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
                }

                HStack(spacing: 10) {
                    labeledField("Account Label", text: $label, placeholder: "Optional alias")
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("providers.lbl_wire_protocol", fallback: "Protocol")).font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        Picker("", selection: $protocolType) {
                            ForEach(allProtocolOptions, id: \.self) { opt in
                                Text(LapwingTheme.protocolDisplayName(opt)).tag(opt)
                            }
                        }
                        .labelsHidden()
                    }
                    .frame(width: 175)
                }

                labeledField(model.t("providers.modal_base_url_label", fallback: "API Base URL"), text: $baseURL, placeholder: "https://api.openai.com/v1", mono: true)

                if isVertexType(protocolType) {
                    HStack(spacing: 10) {
                        labeledField(model.t("providers.lbl_project_id", fallback: "Project ID"), text: $vertexProjectID, placeholder: "gcp-project", mono: true)
                        labeledField(model.t("providers.lbl_location", fallback: "Location"), text: $vertexLocation, placeholder: "us-central1", mono: true)
                    }
                }

                // API Key with Reveal + Copy
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text(model.t("providers.modal_api_key_label", fallback: "API Key")).font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        Spacer()
                        Button(revealKey ? model.t("providers.modal_collapse_connection", fallback: "Hide") : model.t("providers.credentials_json_reveal", fallback: "Reveal")) {
                            Task {
                                if !revealKey && keyRevealedValue == nil {
                                    if let sec = try? await model.admin.revealProviderSecret(provider.name), !sec.isEmpty {
                                        keyRevealedValue = sec
                                        apiKey = sec
                                    }
                                }
                                revealKey.toggle()
                            }
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))

                        Button(model.t("common.copy", fallback: "Copy")) {
                            Task {
                                let val: String
                                if let revealed = keyRevealedValue {
                                    val = revealed
                                } else if let fetched = try? await model.admin.revealProviderSecret(provider.name), !fetched.isEmpty {
                                    val = fetched
                                } else {
                                    val = apiKey
                                }
                                model.copyToClipboard(val)
                            }
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text500(scheme))
                    }
                    Group {
                        if revealKey { TextField("API key", text: $apiKey) }
                        else { SecureField("API key (leave masked to keep)", text: $apiKey) }
                    }
                    .textFieldStyle(.plain)
                    .font(.system(size: 12, design: .monospaced))
                    .padding(.horizontal, 10).padding(.vertical, 7)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    .onChange(of: apiKey) { _, _ in onDirtyChange(true) }
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))

                Text(model.t("providers.section_billing_limits", fallback: "Billing & Limits"))
                    .font(.system(size: 12, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))

                HStack(spacing: 10) {
                    labeledField(model.t("providers.lbl_api_key_expiry", fallback: "Key Expiry"), text: $apiKeyExpiresAt, placeholder: "YYYY-MM-DD", mono: true)
                    labeledField(model.t("providers.lbl_payg_amount", fallback: "PAYG ($)"), text: $paygAmount, placeholder: "0.00", mono: true)
                    labeledField(model.t("providers.lbl_monthly_amount", fallback: "Monthly ($)"), text: $monthlyAmount, placeholder: "0.00", mono: true)
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("providers.provider_free_label", fallback: "Tier")).font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        Picker("", selection: $providerTier) {
                            Text(model.t("providers.model_free_auto", fallback: "Auto")).tag(0)
                            Text(model.t("providers.modal_model_tier_free", fallback: "Free")).tag(1)
                            Text(model.t("providers.modal_model_tier_paid", fallback: "Paid")).tag(2)
                        }
                        .labelsHidden()
                    }
                    .frame(width: 90)
                }

                HStack(spacing: 10) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("providers.lbl_rate_limit_scope", fallback: "Limit Scope")).font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        Picker("", selection: $quotaMode) {
                            Text(model.t("providers.quota_mode_provider", fallback: "Per provider")).tag("provider")
                            Text(model.t("providers.quota_mode_model", fallback: "Per model")).tag("model")
                        }
                        .labelsHidden()
                    }
                    .frame(width: 130)
                    labeledField("RPM", text: $rpm, placeholder: "—", mono: true)
                    labeledField("RPD", text: $rpd, placeholder: "—", mono: true)
                    labeledField("TPM", text: $tpm, placeholder: "—", mono: true)
                    labeledField("TPD", text: $tpd, placeholder: "—", mono: true)
                }

                HStack(alignment: .top, spacing: 10) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("\(model.t("providers.lbl_custom_headers", fallback: "Custom Headers")) (Key: Value)").font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        TextEditor(text: $headersText)
                            .font(.system(size: 11, design: .monospaced))
                            .frame(height: 60)
                            .padding(4)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                    VStack(alignment: .leading, spacing: 4) {
                        Text("\(model.t("providers.lbl_custom_body", fallback: "Custom Body")) (key=value)").font(.system(size: 10.5, weight: .semibold)).foregroundStyle(LapwingTheme.text500(scheme))
                        TextEditor(text: $bodyText)
                            .font(.system(size: 11, design: .monospaced))
                            .frame(height: 60)
                            .padding(4)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                }

                HStack {
                    Button {
                        onRequestDelete()
                    } label: {
                        Label(model.t("providers.btn_delete", fallback: "Delete provider"), systemImage: "trash")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.rose))

                    Spacer()

                    Button(model.t("common.cancel", fallback: "Cancel")) {
                        editExpanded = false
                        onDirtyChange(false)
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button(savingConfig ? model.t("common.saving", fallback: "Saving…") : model.t("providers.modal_save_edit", fallback: "Save Changes")) {
                        Task { await saveEditedConfig() }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(savingConfig)
                }
            }
        }
    }

    private func labeledField(_ title: String, text: Binding<String>, placeholder: String, mono: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.system(size: 10.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.text500(scheme))
            TextField(placeholder, text: text)
                .textFieldStyle(.plain)
                .font(.system(size: 11.5, design: mono ? .monospaced : .default))
                .padding(.horizontal, 9).padding(.vertical, 6)
                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                .onChange(of: text.wrappedValue) { _, _ in onDirtyChange(true) }
        }
        .frame(maxWidth: .infinity)
    }

    private var filteredModels: [String] {
        let q = modelSearch.trimmingCharacters(in: .whitespaces).lowercased()
        return models.filter { m in
            if !q.isEmpty && !m.lowercased().contains(q) { return false }
            let st = modelStatus[m]
            switch modelFilter {
            case .all: return true
            case .selected: return st?.disabled != true
            case .free: return isFreeModelName(m) || provider.modelFree?[m] == true
            case .paid: return !isFreeModelName(m) && provider.modelFree?[m] != true
            case .multimodal: return isMultimodalModelName(m)
            case .special: return m.contains(":") || m.contains("preview") || m.contains("exp")
            }
        }
    }

    private var modelsTableCard: some View {
        let verified = models.filter { modelStatus[$0]?.available == true && modelStatus[$0]?.disabled != true }.count
        let visible = filteredModels

        return LapwingCard(padding: 0, cornerRadius: 12) {
            VStack(spacing: 0) {
                // Header
                HStack(spacing: 8) {
                    Text(model.t("providers.col_models_count", fallback: "Models"))
                        .font(.system(size: 13, weight: .bold))
                    StatusPill(text: "\(verified)/\(models.count) verified", color: verified > 0 ? LapwingTheme.emerald : LapwingTheme.text400(scheme))
                    Spacer()

                    Button {
                        Task { await fetchProviderModels() }
                    } label: {
                        HStack(spacing: 4) {
                            if fetchingModels { ProgressView().controlSize(.mini).scaleEffect(0.75) }
                            else { Image(systemName: "arrow.triangle.2.circlepath").font(.system(size: 10.5)) }
                            Text(model.t("providers.btn_fetch_models_row", fallback: "Fetch"))
                        }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(fetchingModels)

                    if testingModels {
                        Button("\(model.t("providers.btn_stop_probe", fallback: "Stop")) (\(testedCount)/\(totalToTest))") {
                            stopTesting = true
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.amber))
                    } else {
                        Button {
                            Task { await testAllModels(visible.isEmpty ? models : visible) }
                        } label: {
                            Label(model.t("providers.btn_batch_probe", fallback: "Test all models"), systemImage: "bolt.fill")
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.violet500))
                        .disabled(models.isEmpty)
                    }

                    Button(model.t("providers.btn_disable_failed", fallback: "Disable failed")) {
                        Task { await disableFailedModels() }
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(!models.contains { modelStatus[$0]?.available == false && modelStatus[$0]?.disabled != true })
                }
                .padding(.horizontal, 14).padding(.vertical, 10)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Filter row + Quick select menu
                HStack(spacing: 8) {
                    HStack(spacing: 5) {
                        Image(systemName: "magnifyingglass").font(.system(size: 11)).foregroundStyle(LapwingTheme.text400(scheme))
                        TextField(model.t("providers.search_model_short", fallback: "Search models..."), text: $modelSearch)
                            .textFieldStyle(.plain)
                            .font(.system(size: 11.5))
                    }
                    .padding(.horizontal, 9).padding(.vertical, 5)
                    .frame(width: 170)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 4) {
                            ForEach(ModelFilter.allCases) { f in
                                let active = modelFilter == f
                                Button(model.t(f.localizedKey, fallback: f.title)) { modelFilter = f }
                                    .buttonStyle(.plain)
                                    .font(.system(size: 10.5, weight: active ? .semibold : .medium))
                                    .foregroundStyle(active ? .white : LapwingTheme.text500(scheme))
                                    .padding(.horizontal, 8).padding(.vertical, 3.5)
                                    .background(Capsule().fill(active ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
                            }
                        }
                    }

                    Menu(model.t("providers.modal_model_quick_select", fallback: "Quick select")) {
                        Button("Enable all visible") { Task { await bulkSetDisabled(visible, disabled: false) } }
                        Button("Disable all visible") { Task { await bulkSetDisabled(visible, disabled: true) } }
                        Button("Enable verified only") {
                            Task {
                                for m in models {
                                    let isOK = modelStatus[m]?.available == true
                                    _ = try? await model.admin.setModelStatus(provider: provider.name, model: m, disabled: !isOK)
                                    modelStatus[m, default: ModelHealth()].disabled = !isOK
                                }
                                await model.fetchConfig()
                            }
                        }
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                }
                .padding(.horizontal, 14).padding(.vertical, 8)
                .background(LapwingTheme.surface(scheme).opacity(0.4))

                Divider().background(LapwingTheme.borderSubtle(scheme))

                // Add model input
                HStack(spacing: 8) {
                    Image(systemName: "plus").font(.system(size: 10.5)).foregroundStyle(LapwingTheme.text400(scheme))
                    TextField("+ Enter to add model ID (comma-separated supported)", text: $newModelInput)
                        .textFieldStyle(.plain)
                        .font(.system(size: 11.5, design: .monospaced))
                        .onSubmit { Task { await addModelToProvider() } }
                }
                .padding(.horizontal, 14).padding(.vertical, 8)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                if visible.isEmpty {
                    Text(model.t("providers.empty_filtered_models", fallback: "No models match the current filter."))
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 24)
                } else {
                    let shown = showAllDetailModels ? visible : Array(visible.prefix(120))
                    LazyVStack(spacing: 0) {
                        ForEach(Array(modelsRowStreamer.slice(shown)), id: \.self) { m in
                            modelRow(m)
                            Divider().background(LapwingTheme.borderSubtle(scheme).opacity(0.6))
                        }
                        if !showAllDetailModels && visible.count > 120 {
                            Button {
                                showAllDetailModels = true
                            } label: {
                                Text(
                                    model.t("providers.btn_show_all_models", fallback: "Show all ({{count}})")
                                        .replacingOccurrences(of: "{{count}}", with: "\(visible.count)")
                                )
                                .font(.system(size: 11.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 10)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .streamRows(modelsRowStreamer, count: shown.count, signature: provider.name)
                }
            }
        }
    }

    private func modelRow(_ m: String) -> some View {
        let st = modelStatus[m]
        let isDisabled = st?.disabled == true
        let errText = (st?.error ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let errOpen = expandedErrorModel == m

        return VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 9) {
                LapwingCheckbox(
                    checked: Binding(
                        get: { !isDisabled },
                        set: { enabled in
                            Task {
                                _ = try? await model.admin.setModelStatus(provider: provider.name, model: m, disabled: !enabled)
                                modelStatus[m, default: ModelHealth()].disabled = !enabled
                                await model.fetchConfig()
                            }
                        }
                    ),
                    size: 14
                )

                Text(m)
                    .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                    .foregroundStyle(isDisabled ? LapwingTheme.text400(scheme) : LapwingTheme.text900(scheme))
                    .lineLimit(1)

                if isFreeModelName(m) {
                    StatusPill(text: model.t("providers.modal_model_tier_free", fallback: "Free"), color: LapwingTheme.emerald)
                }
                if let score = model.modelScores[m] {
                    ModelScoreBadgeView(entry: score)
                }
                Spacer(minLength: 4)

                Button {
                    editingContextModel = editingContextModel == m ? nil : m
                } label: {
                    let ctxVal = modelContext[m]
                    HStack(spacing: 3) {
                        Text(ctxVal.flatMap { $0 > 0 ? LapwingTheme.formatContext($0) : nil } ?? "Ctx")
                            .font(.system(size: 10, weight: .semibold, design: .monospaced))
                        Image(systemName: "pencil")
                            .font(.system(size: 8))
                    }
                    .foregroundStyle(ctxVal.map { $0 > 0 } == true ? LapwingTheme.text700(scheme) : LapwingTheme.text400(scheme))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2.5)
                    .background(RoundedRectangle(cornerRadius: 5).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                }
                .buttonStyle(.plain)
                .help("Edit context window")
                .popover(isPresented: Binding(
                    get: { editingContextModel == m },
                    set: { if !$0 { editingContextModel = nil } }
                ), arrowEdge: .bottom) {
                    ModelContextEditorPopover(
                        modelID: m,
                        providers: [(id: provider.name, name: (provider.label?.isEmpty == false) ? "\(provider.name) · \(provider.label!)" : provider.name)],
                        initialContext: modelContext[m],
                        onSave: { provID, ctx in
                            do {
                                _ = try await model.admin.setModelContext(provider: provID, model: m, context: ctx)
                                if let ctx, ctx > 0 {
                                    modelContext[m] = ctx
                                } else {
                                    modelContext.removeValue(forKey: m)
                                }
                                await model.fetchConfig()
                                await model.fetchRoutes()
                                return nil
                            } catch {
                                return error.localizedDescription
                            }
                        },
                        onClose: { editingContextModel = nil }
                    )
                }

                if let st {
                    if st.disabled == true {
                        StatusPill(text: model.t("providers.status_disabled", fallback: "Disabled"), color: LapwingTheme.text400(scheme))
                    } else if st.available {
                        StatusPill(text: st.latencyMS.map { "\($0)ms" } ?? "OK", color: LapwingTheme.emerald)
                    } else {
                        Button {
                            expandedErrorModel = errOpen ? nil : m
                        } label: {
                            StatusPill(text: classifyProbeError(st.error), color: LapwingTheme.rose)
                        }
                        .buttonStyle(.plain)
                    }
                } else {
                    Text(model.t("providers.status_untested", fallback: "Untested"))
                        .font(.system(size: 10.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                }

                Button {
                    model.pendingPlaygroundModel = m
                    model.selectedTab = .playground
                } label: {
                    Image(systemName: "play.fill")
                        .font(.system(size: 10))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
                        .padding(4)
                }
                .buttonStyle(.plain)
                .help(model.t("providers.btn_open_playground", fallback: "Open in Playground"))

                Button {
                    Task { await removeModel(m) }
                } label: {
                    Image(systemName: "trash")
                        .font(.system(size: 10.5))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .padding(4)
                }
                .buttonStyle(.plain)
                .help(model.t("providers.tip_remove_from_list", fallback: "Remove model"))
            }

            if errOpen && !errText.isEmpty {
                Text(errText)
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                    .textSelection(.enabled)
                    .padding(.horizontal, 9).padding(.vertical, 5)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.tint50(LapwingTheme.rose, scheme)))
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    private var logsTabContent: some View {
        VStack(spacing: 0) {
            HStack {
                Text(
                    model.t("providers.logs_recent_title", fallback: "Recent requests for {{name}}")
                        .replacingOccurrences(of: "{{name}}", with: provider.name)
                )
                    .font(.system(size: 12.5, weight: .semibold))
                Spacer()
                Button("\(model.t("providers.btn_goto_all_logs", fallback: "Go to all logs")) >") {
                    model.pendingLogsProvider = provider.name
                    model.selectedTab = .logs
                }
                .buttonStyle(.plain)
                .font(.system(size: 11.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.violet500, scheme))
            }
            .padding(.horizontal, 20).padding(.vertical, 12)

            Divider().background(LapwingTheme.borderSubtle(scheme))

            let cols = logColumns
            let spacing: CGFloat = 8
            let hPad: CGFloat = 20
            let contentWidth = logsColumnStore.totalWidth(for: cols, spacing: spacing, horizontalPadding: hPad)
            let timeSpec = plCol("time", in: cols)
            let modelSpec = plCol("model", in: cols)
            let statusSpec = plCol("status", in: cols)
            let tokensSpec = plCol("tokens", in: cols)
            let latSpec = plCol("latency", in: cols)
            let errSpec = plCol("error", in: cols)

            GeometryReader { geo in
                let tableWidth = max(geo.size.width, contentWidth)
                let extra = max(0, tableWidth - contentWidth)
                ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                    VStack(spacing: 0) {
                        HStack(spacing: spacing) {
                            if logsColumnStore.isVisible(timeSpec) {
                                ResizableColumnHeaderCell(store: logsColumnStore, spec: timeSpec, alignment: .leading) {
                                    Text(timeSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                            ResizableColumnHeaderCell(store: logsColumnStore, spec: modelSpec, alignment: .leading, extraWidth: extra) {
                                Text(modelSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                            }
                            if logsColumnStore.isVisible(statusSpec) {
                                ResizableColumnHeaderCell(store: logsColumnStore, spec: statusSpec, alignment: .center) {
                                    Text(statusSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .center)
                                }
                            }
                            if logsColumnStore.isVisible(tokensSpec) {
                                ResizableColumnHeaderCell(store: logsColumnStore, spec: tokensSpec, alignment: .trailing) {
                                    Text(tokensSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                                }
                            }
                            if logsColumnStore.isVisible(latSpec) {
                                ResizableColumnHeaderCell(store: logsColumnStore, spec: latSpec, alignment: .trailing) {
                                    Text(latSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .trailing)
                                }
                            }
                            if logsColumnStore.isVisible(errSpec) {
                                ResizableColumnHeaderCell(store: logsColumnStore, spec: errSpec, alignment: .leading) {
                                    Text(errSpec.title).lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                }
                            }
                        }
                        .font(.system(size: 10.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text400(scheme))
                        .padding(.horizontal, hPad).padding(.vertical, 8)
                        .background(LapwingTheme.surface(scheme).opacity(0.5))
                        .columnVisibilityMenu(store: logsColumnStore, columns: cols)

                        Divider().background(LapwingTheme.borderSubtle(scheme))

                        if loadingLogs {
                            ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
                        } else if providerLogs.isEmpty {
                            Text(model.t("providers.logs_empty_title", fallback: "No logs recorded for this provider yet."))
                                .font(.system(size: 12))
                                .foregroundStyle(LapwingTheme.text400(scheme))
                                .frame(maxWidth: .infinity, maxHeight: .infinity)
                        } else {
                            ScrollView(.vertical) {
                                LazyVStack(spacing: 0) {
                                    ForEach(logsRowStreamer.slice(providerLogs)) { log in
                                        HStack(spacing: spacing) {
                                            if logsColumnStore.isVisible(timeSpec) {
                                                Text(LapwingTheme.shortTime(log.timestamp))
                                                    .font(.system(size: 10.5, design: .monospaced))
                                                    .foregroundStyle(LapwingTheme.text500(scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logsColumnStore.width(for: timeSpec), alignment: .leading)
                                                    .clipped()
                                            }
                                            Text(log.model ?? log.requestedModel ?? "—")
                                                .font(.system(size: 11, design: .monospaced))
                                                .lineLimit(1)
                                                .frame(width: logsColumnStore.width(for: modelSpec) + extra, alignment: .leading)
                                                .clipped()
                                            if logsColumnStore.isVisible(statusSpec) {
                                                StatusPill(
                                                    text: "\(log.statusCode ?? ((log.success ?? true) ? 200 : 500))",
                                                    color: (log.success ?? true) ? LapwingTheme.emerald : LapwingTheme.rose
                                                )
                                                .frame(width: logsColumnStore.width(for: statusSpec), alignment: .center)
                                                .clipped()
                                            }
                                            if logsColumnStore.isVisible(tokensSpec) {
                                                Text(LapwingTheme.formatCompact(log.totalTokens ?? 0))
                                                    .font(.system(size: 10.5, design: .monospaced))
                                                    .lineLimit(1)
                                                    .frame(width: logsColumnStore.width(for: tokensSpec), alignment: .trailing)
                                                    .clipped()
                                            }
                                            if logsColumnStore.isVisible(latSpec) {
                                                Text(LapwingTheme.formatLatency(log.durationMS))
                                                    .font(.system(size: 10.5, design: .monospaced))
                                                    .lineLimit(1)
                                                    .frame(width: logsColumnStore.width(for: latSpec), alignment: .trailing)
                                                    .clipped()
                                            }
                                            if logsColumnStore.isVisible(errSpec) {
                                                Text(log.errorMsg ?? "")
                                                    .font(.system(size: 10))
                                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                                    .lineLimit(1)
                                                    .frame(width: logsColumnStore.width(for: errSpec), alignment: .leading)
                                                    .clipped()
                                            }
                                        }
                                        .padding(.horizontal, hPad).padding(.vertical, 8)
                                        Divider().background(LapwingTheme.borderSubtle(scheme).opacity(0.6))
                                    }
                                }
                            }
                            .streamRows(logsRowStreamer, count: providerLogs.count, signature: provider.name)
                        }
                    }
                    .frame(width: tableWidth, alignment: .leading)
                }
            }
        }
    }

    // MARK: - Detail Actions

    private func saveEditedConfig() async {
        savingConfig = true
        configError = nil
        defer { savingConfig = false }

        var updated = provider
        updated.label = label.trimmingCharacters(in: .whitespaces).isEmpty ? nil : label.trimmingCharacters(in: .whitespaces)
        updated.type = protocolType
        updated.baseURL = baseURL.trimmingCharacters(in: .whitespaces)
        updated.apiKey = apiKey
        updated.authType = isVertexType(protocolType) ? vertexAuthMode : "api_key"
        updated.projectID = isVertexType(protocolType) && !vertexProjectID.isEmpty ? vertexProjectID : nil
        updated.location = isVertexType(protocolType) && !vertexLocation.isEmpty ? vertexLocation : nil
        updated.credentialsJSON = isVertexType(protocolType) && !credentialsJSON.isEmpty ? credentialsJSON : nil
        updated.free = providerTier == 1 ? true : (providerTier == 2 ? false : nil)
        updated.apiKeyExpiresAt = apiKeyExpiresAt.trimmingCharacters(in: .whitespaces).isEmpty ? nil : apiKeyExpiresAt.trimmingCharacters(in: .whitespaces)
        updated.paygAmount = Double(paygAmount)
        updated.monthlyAmount = Double(monthlyAmount)
        updated.quotaMode = quotaMode
        var q = QuotaSpec()
        q.rpm = Int(rpm); q.rpd = Int(rpd); q.tpm = Int(tpm); q.tpd = Int(tpd)
        updated.quotaSpec = (q.rpm != nil || q.rpd != nil || q.tpm != nil || q.tpd != nil) ? q : nil
        updated.customHeaders = parseHeaderLines(headersText)
        updated.customBody = parseBodyLines(bodyText)
        updated.models = models
        updated.modelStatus = modelStatus

        if let err = await onSave(updated) {
            configError = err
        } else {
            onDirtyChange(false)
            editExpanded = false
        }
    }

    private func fetchProviderModels() async {
        fetchingModels = true
        defer { fetchingModels = false }
        do {
            let res = try await model.admin.fetchModels(provider: provider)
            if let list = res.models, !list.isEmpty {
                models = list
                var updated = provider
                updated.models = list
                _ = await onSave(updated)
                model.statusMessage = "Fetched \(list.count) model(s) for \(provider.name)"
            }
        } catch {
            model.errorMessage = error.localizedDescription
        }
    }

    private func testAllModels(_ list: [String]) async {
        testingModels = true
        stopTesting = false
        testedCount = 0
        totalToTest = list.count
        for m in list {
            if stopTesting { break }
            if let res = try? await model.admin.testModel(provider: provider.name, model: m) {
                let ok = res.status == "healthy" && (res.error ?? "").isEmpty
                modelStatus[m] = ModelHealth(
                    available: ok,
                    disabled: modelStatus[m]?.disabled,
                    latencyMS: res.latencyMS,
                    error: res.error,
                    updatedAt: res.updatedAt
                )
            }
            testedCount += 1
        }
        testingModels = false
        await model.fetchConfig()
        await model.fetchRoutes()
    }

    private func disableFailedModels() async {
        let failed = models.filter { modelStatus[$0]?.available == false && modelStatus[$0]?.disabled != true }
        await bulkSetDisabled(failed, disabled: true)
    }

    private func bulkSetDisabled(_ list: [String], disabled: Bool) async {
        for m in list {
            _ = try? await model.admin.setModelStatus(provider: provider.name, model: m, disabled: disabled)
            modelStatus[m, default: ModelHealth()].disabled = disabled
        }
        await model.fetchConfig()
    }

    private func addModelToProvider() async {
        let parts = newModelInput.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        guard !parts.isEmpty else { return }
        for part in parts where !models.contains(part) { models.append(part) }
        newModelInput = ""
        var updated = provider
        updated.models = models
        _ = await onSave(updated)
    }

    private func removeModel(_ m: String) async {
        models.removeAll { $0 == m }
        modelStatus.removeValue(forKey: m)
        var updated = provider
        updated.models = models
        updated.modelStatus = modelStatus
        _ = await onSave(updated)
    }

    private func loadProviderLogs() async {
        loadingLogs = true
        defer { loadingLogs = false }
        if let res = try? await model.admin.logs(page: 1, pageSize: 40, provider: provider.name) {
            providerLogs = res.items
        }
    }
}
