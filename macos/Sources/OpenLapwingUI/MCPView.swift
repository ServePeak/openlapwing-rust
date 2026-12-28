import Foundation
import LapwingClient
import SwiftUI

// MARK: - Rich DTOs matching Go /api/mcp/library, /api/mcp/templates, /api/mcp/registry/search

private struct MCPAgentColumn: Codable, Identifiable, Sendable {
    let id: String
    let name: String
    let configPath: String?
    let detected: Bool?

    enum CodingKeys: String, CodingKey {
        case id, name, detected
        case configPath = "config_path"
    }
}

private struct MCPAgentSpecPreviewDTO: Codable, Sendable {
    let name: String?
    let transport: String?
    let command: String?
    let args: [String]?
    let env: [String: String]?
    let url: String?
    let headers: [String: String]?
}

private struct MCPMatrixCell: Codable, Sendable {
    let desired: Bool?
    let actual: Bool?
    let inSync: Bool?
    let error: String?
    let actualSpec: MCPAgentSpecPreviewDTO?

    var isMismatch: Bool {
        let actualPresent = actual ?? false
        let synced = inSync ?? ((desired ?? false) == actualPresent)
        return (actualPresent && !synced) || (!synced && actualSpec != nil)
    }

    enum CodingKeys: String, CodingKey {
        case desired, actual, error
        case inSync = "in_sync"
        case actualSpec = "actual_spec"
    }
}

private struct MCPConflictTarget: Identifiable {
    var id: String { "\(name):\(agentID)" }
    let name: String
    let agentID: String
    let agentName: String
    let isBuiltin: Bool
    let message: String
    let actualSpec: MCPAgentSpecPreviewDTO?
    let librarySummary: String?
}

private struct MCPMatrixBuiltin: Codable, Sendable {
    let name: String?
    let endpoint: String?
    let cells: [String: MCPMatrixCell]?
}

private struct MCPMatrixServerSpec: Codable, Identifiable, Sendable {
    var id: String { name }
    let name: String
    let transport: String?
    let command: String?
    let args: [String]?
    let env: [String: String]?
    let url: String?
    let headers: [String: String]?
    let description: String?
    let agents: [String: Bool]?
    let hubEnabled: Bool?

    enum CodingKeys: String, CodingKey {
        case name, transport, command, args, env, url, headers, description, agents
        case hubEnabled = "hub_enabled"
    }
}

private struct MCPMatrixRow: Codable, Identifiable, Sendable {
    var id: String { server.name }
    let server: MCPMatrixServerSpec
    let cells: [String: MCPMatrixCell]?
    let hubSupported: Bool?

    enum CodingKeys: String, CodingKey {
        case server, cells
        case hubSupported = "hub_supported"
    }
}

private struct MCPMatrixViewDTO: Codable, Sendable {
    let agents: [MCPAgentColumn]?
    let builtin: MCPMatrixBuiltin?
    let servers: [MCPMatrixRow]?
    let hubEndpoint: String?
    let builtinEndpoint: String?
    let hasAPIKey: Bool?

    enum CodingKeys: String, CodingKey {
        case agents, builtin, servers
        case hubEndpoint = "hub_endpoint"
        case builtinEndpoint = "builtin_endpoint"
        case hasAPIKey = "has_api_key"
    }
}

private struct MCPTemplateDTO: Codable, Identifiable, Sendable {
    let id: String
    let name: String?
    let title: String?
    let description: String?
    let transport: String?
    let command: String?
    let args: [String]?
    let env: [String: String]?
    let url: String?
    let headers: [String: String]?
}

private struct MCPRegistryHitDTO: Codable, Identifiable, Sendable {
    var id: String { registryName ?? suggestedName ?? UUID().uuidString }
    let registryName: String?
    let suggestedName: String?
    let title: String?
    let description: String?
    let version: String?
    let transport: String?
    let command: String?
    let args: [String]?
    let env: [String: String]?
    let url: String?
    let headers: [String: String]?

    enum CodingKeys: String, CodingKey {
        case title, description, version, transport, command, args, env, url, headers
        case registryName = "registry_name"
        case suggestedName = "suggested_name"
    }
}

private struct MCPToolRich: Codable, Identifiable, Sendable {
    var id: String { name }
    let name: String
    let description: String?
}

struct MCPView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    @State private var matrix: MCPMatrixViewDTO?
    @State private var templates: [MCPTemplateDTO] = []
    @State private var toolsRich: [MCPToolRich] = []
    @State private var showConfigPaths = false
    @StateObject private var columnStore = TableColumnStore(tableID: "mcp_matrix")
    @StateObject private var rowStreamer = TableRowStreamer(viewportCap: 20, stepDelayMs: 14)

    private var matrixColumns: [TableColumnSpec] {
        var cols: [TableColumnSpec] = [
            TableColumnSpec(id: "server", title: model.t("mcplib.col_server", fallback: "Server"), defaultWidth: 260, minWidth: 160, maxWidth: 640, hideable: false),
        ]
        for col in agentColumns {
            cols.append(TableColumnSpec(id: "agent.\(col.id)", title: col.name, defaultWidth: 94, minWidth: 66, maxWidth: 200))
        }
        cols.append(TableColumnSpec(id: "actions", title: model.t("providers.col_actions", fallback: "Actions"), defaultWidth: 80, minWidth: 64, maxWidth: 160, hideable: false))
        return cols
    }

    private func mCol(_ id: String, in cols: [TableColumnSpec]) -> TableColumnSpec {
        cols.first(where: { $0.id == id }) ?? cols[0]
    }
    @State private var syncingAll = false
    @State private var busyCellKey: String?
    @State private var toast: (kind: ToastPillView.Kind, text: String)?

    // Modals & Drawers
    @State private var showBuiltinDrawer = false
    @State private var snippetTab = "claude"
    @State private var showPasteModal = false
    @State private var pasteText = ""
    @State private var pasteAgentIDs: Set<String> = []
    @State private var pasteImporting = false

    @State private var showServerDrawer = false
    @State private var drawerTab = "manual"
    @State private var editingServerName: String?
    @State private var srvName = ""
    @State private var srvTransport = "stdio"
    @State private var srvCommand = ""
    @State private var srvArgsText = ""
    @State private var srvEnvText = ""
    @State private var srvURL = ""
    @State private var srvHeadersText = ""
    @State private var srvDesc = ""
    @State private var srvAgents: Set<String> = []
    @State private var savingServer = false

    @State private var regQuery = ""
    @State private var regHits: [MCPRegistryHitDTO] = []
    @State private var regLoading = false
    @State private var deleteTarget: MCPMatrixServerSpec?
    @State private var conflictTarget: MCPConflictTarget?
    @State private var resolvingConflict = false

    private static let defaultAgents: [MCPAgentColumn] = [
        .init(id: "codex", name: "Codex", configPath: "~/.codex/config.toml", detected: false),
        .init(id: "claude", name: "Claude Code", configPath: "~/.claude.json", detected: false),
        .init(id: "opencode", name: "OpenCode", configPath: "~/.config/opencode/opencode.json", detected: false),
        .init(id: "agy", name: "Antigravity CLI", configPath: "~/.gemini/config/mcp_config.json", detected: false),
        .init(id: "pi", name: "Pi", configPath: "~/.pi/agent/mcp.json", detected: false),
        .init(id: "openclaw", name: "OpenClaw", configPath: "~/.openclaw/openclaw.json", detected: false),
        .init(id: "hermes", name: "Hermes", configPath: "~/.hermes/config.yaml", detected: false),
    ]

    private var agentColumns: [MCPAgentColumn] {
        if let cols = matrix?.agents, !cols.isEmpty { return cols }
        return Self.defaultAgents
    }

    private var endpoint: String {
        matrix?.builtinEndpoint ?? matrix?.builtin?.endpoint ?? model.mcpAgentStatus?.endpoint ?? "http://127.0.0.1:\(model.health?.port ?? "8399")/mcp"
    }

    private var hasAPIKey: Bool {
        matrix?.hasAPIKey ?? model.mcpAgentStatus?.hasAPIKey ?? false
    }

    var body: some View {
        ZStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    headerRow
                    matrixCard
                }
                .padding(24)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            if showBuiltinDrawer {
                builtinDetailsDrawer
            }
            if showPasteModal {
                pasteConfigModal
            }
            if showServerDrawer {
                serverEditorDrawer
            }
            if let conflict = conflictTarget {
                conflictResolutionModal(conflict)
            }
            if let del = deleteTarget {
                CenteredModal(width: 440, onClose: { deleteTarget = nil }) {
                    ConfirmDialogView(
                        title: model.t("mcplib.delete", fallback: "Delete MCP Server"),
                        subtitle: del.name,
                        description: model.t("mcplib.delete_confirm", fallback: "Remove '\(del.name)' from the MCP library and uninstall it from every synced agent config file?").replacingOccurrences(of: "{{name}}", with: del.name),
                        icon: "trash.fill",
                        confirmLabel: model.t("mcplib.delete", fallback: "Delete"),
                        cancelLabel: model.t("mcplib.cancel", fallback: "Cancel"),
                        variant: .danger,
                        onConfirm: {
                            let name = del.name
                            deleteTarget = nil
                            Task { await deleteServer(name) }
                        },
                        onCancel: { deleteTarget = nil }
                    )
                }
            }

            if let toast {
                VStack {
                    Spacer()
                    HStack {
                        Spacer()
                        ToastPillView(kind: toast.kind, text: toast.text) { self.toast = nil }
                    }
                    .padding(22)
                }
            }
        }
        .onAppear {
            Task { await loadAll() }
        }
    }

    // MARK: - Header

    private var headerRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(model.t("nav.mcp", fallback: "MCP Server"))
                .font(.system(size: 26, weight: .bold))
                .foregroundStyle(LapwingTheme.text900(scheme))
            Text(model.t("mcplib.page_subtitle", fallback: "Configure once, switch per agent: ticking writes this MCP into that agent's config file."))
                .font(.system(size: 12.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    // MARK: - Main Matrix Card

    private var matrixCard: some View {
        VStack(spacing: 0) {
            // Card Header
            HStack(spacing: 12) {
                Image(systemName: "square.stack.3d.up")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(LapwingTheme.violetSoft)
                VStack(alignment: .leading, spacing: 2) {
                    Text(model.t("mcplib.title", fallback: "MCP server matrix"))
                        .font(.system(size: 14.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text(model.t("mcplib.subtitle", fallback: "One row per MCP, one column per agent. Tick to enable."))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
                Spacer()

                HStack(spacing: 8) {
                    Button {
                        Task { await addHubServer() }
                    } label: {
                        Label("Add Hub", systemImage: "point.3.connected.trianglepath.dotted")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button {
                        pasteText = ""
                        pasteAgentIDs = Set(agentColumns.filter { $0.detected == true }.map(\.id))
                        showPasteModal = true
                    } label: {
                        Label(model.t("mcplib.paste", fallback: "Paste config"), systemImage: "doc.on.clipboard")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())

                    Button {
                        Task { await syncAll() }
                    } label: {
                        Label(syncingAll ? model.t("common.loading", fallback: "Syncing…") : model.t("mcplib.sync_all", fallback: "Sync all"), systemImage: "arrow.triangle.2.circlepath")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(syncingAll)

                    Button {
                        openAddServer()
                    } label: {
                        Label(model.t("mcplib.add", fallback: "Add server"), systemImage: "plus")
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 15)

            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Info Strip
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "info.circle")
                        .font(.system(size: 12.5))
                        .foregroundStyle(LapwingTheme.violetSoft)
                        .padding(.top, 1)
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("mcplib.explain", fallback: "Tick = write this MCP's command/URL into the agent's config file; untick = remove that entry. Nothing is copied or installed, other settings are untouched. Start a new session to take effect."))
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        Button {
                            withAnimation(.easeInOut(duration: 0.15)) { showConfigPaths.toggle() }
                        } label: {
                            HStack(spacing: 4) {
                                Image(systemName: showConfigPaths ? "chevron.down" : "chevron.right")
                                    .font(.system(size: 9, weight: .bold))
                                Text(model.t("mcplib.where", fallback: "Where are the config files?"))
                                    .font(.system(size: 11, weight: .semibold))
                            }
                            .foregroundStyle(LapwingTheme.violetSoft)
                        }
                        .buttonStyle(.plain)

                        if showConfigPaths {
                            VStack(alignment: .leading, spacing: 3) {
                                ForEach(agentColumns) { col in
                                    HStack(spacing: 8) {
                                        Text(col.name)
                                            .font(.system(size: 11, weight: .semibold))
                                            .frame(width: 115, alignment: .leading)
                                        Text(LapwingTheme.shortenHomePath(col.configPath))
                                            .font(.system(size: 10.5, design: .monospaced))
                                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                                            .textSelection(.enabled)
                                    }
                                }
                            }
                            .padding(.top, 4)
                        }
                    }
                    Spacer()
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 12)
            .background(LapwingTheme.tint50(LapwingTheme.violet500, scheme).opacity(0.65))

            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Table Header + Rows (resizable, horizontally scrollable, right-click column menu)
            let cols = matrixColumns
            let serverSpec = mCol("server", in: cols)
            let actionsSpec = mCol("actions", in: cols)
            let rows = matrix?.servers ?? []
            let contentWidth = columnStore.totalWidth(for: cols, spacing: 0, horizontalPadding: 18)

            GeometryReader { geo in
                let tableWidth = max(geo.size.width, contentWidth)
                let extra = max(0, tableWidth - contentWidth)
                ScrollView(.horizontal, showsIndicators: contentWidth > geo.size.width) {
                    VStack(spacing: 0) {
                        HStack(spacing: 0) {
                            ResizableColumnHeaderCell(store: columnStore, spec: serverSpec, alignment: .leading, extraWidth: extra) {
                                Text(serverSpec.title)
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    .lineLimit(1)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }

                            ForEach(agentColumns) { col in
                                let spec = mCol("agent.\(col.id)", in: cols)
                                if columnStore.isVisible(spec) {
                                    ResizableColumnHeaderCell(store: columnStore, spec: spec, alignment: .center) {
                                        VStack(spacing: 1) {
                                            Text(col.name)
                                                .font(.system(size: 11, weight: .bold))
                                                .foregroundStyle(LapwingTheme.text900(scheme))
                                                .lineLimit(1)
                                            if col.detected != true {
                                                Text(model.t("mcplib.undetected", fallback: "Not detected"))
                                                    .font(.system(size: 9.5))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                                    .lineLimit(1)
                                            }
                                        }
                                        .frame(maxWidth: .infinity)
                                    }
                                }
                            }

                            ResizableColumnHeaderCell(store: columnStore, spec: actionsSpec, alignment: .trailing) {
                                Color.clear.frame(height: 1)
                            }
                        }
                        .padding(.horizontal, 18)
                        .padding(.vertical, 10)
                        .background(LapwingTheme.surface(scheme).opacity(0.45))
                        .columnVisibilityMenu(store: columnStore, columns: cols)

                        Divider().background(LapwingTheme.borderSubtle(scheme))

                        // User Server Rows or Empty State
                        ScrollView(.vertical) {
                            LazyVStack(spacing: 0) {
                                // Pinned Built-in row
                                builtinMatrixRow(cols: cols, extraServerWidth: extra)

                                Divider().background(LapwingTheme.borderSubtle(scheme))

                                if rows.isEmpty {
                                    HStack {
                                        Text(model.t("mcplib.empty_desc", fallback: "No MCP servers of your own yet. Import from installed agents, paste a config snippet, or add one manually."))
                                            .font(.system(size: 12))
                                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                                        Spacer()
                                        Button { openAddServer() } label: {
                                            Label(model.t("mcplib.add", fallback: "Add server"), systemImage: "plus")
                                        }
                                        .buttonStyle(SecondaryGhostButtonStyle())
                                    }
                                    .padding(.horizontal, 18)
                                    .padding(.vertical, 16)
                                } else {
                                    ForEach(rowStreamer.slice(rows)) { row in
                                        userServerRow(row, cols: cols, extraServerWidth: extra)
                                        Divider().background(LapwingTheme.borderSubtle(scheme))
                                    }
                                }
                            }
                        }
                        .streamRows(rowStreamer, count: rows.count, signature: "mcp-matrix")
                    }
                    .frame(width: tableWidth, alignment: .leading)
                }
            }
            .frame(height: min(62 + 66 + CGFloat(rows.isEmpty ? 58 : rows.count * 62), 560))
            .clipped()

            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Footer Legend
            HStack(spacing: 18) {
                legendItem(icon: "checkmark", color: LapwingTheme.emerald, text: model.t("mcplib.cell_synced", fallback: "In sync with the agent config"))
                legendItem(icon: "arrow.triangle.2.circlepath", color: LapwingTheme.amber, text: model.t("mcplib.state_missing", fallback: "Needs sync"))
                legendItem(icon: "exclamationmark.triangle", color: LapwingTheme.rose, text: model.t("mcplib.state_conflict", fallback: "Mismatch"))
                Spacer()
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 11)
            .background(LapwingTheme.surface(scheme).opacity(0.35))
        }
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(LapwingTheme.panel(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
    }

    private func builtinMatrixRow(cols: [TableColumnSpec], extraServerWidth: CGFloat) -> some View {
        let serverSpec = mCol("server", in: cols)
        let actionsSpec = mCol("actions", in: cols)
        return HStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 7) {
                    Image(systemName: "lock")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    Text("lapwing")
                        .font(.system(size: 13, weight: .bold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    StatusPill(text: model.t("mcplib.builtin_badge", fallback: "Built-in"), color: LapwingTheme.violet500)
                }
                Text(model.t("mcplib.builtin_desc", fallback: "Ships with the gateway: image / speech / transcription /..."))
                    .font(.system(size: 11))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .lineLimit(1)
            }
            .frame(width: columnStore.width(for: serverSpec) + extraServerWidth, alignment: .leading)
            .clipped()

            ForEach(agentColumns) { col in
                let spec = mCol("agent.\(col.id)", in: cols)
                if columnStore.isVisible(spec) {
                    let cell = matrix?.builtin?.cells?[col.id]
                    let configured = cell?.actual ?? cell?.desired ?? (model.mcpAgentStatus?.agents?.first(where: { $0.id == col.id })?.configured ?? false)
                    let cellError = cell?.error?.trimmingCharacters(in: .whitespacesAndNewlines)
                    let isMismatch = cell?.isMismatch ?? false
                    VStack(spacing: 2) {
                        LapwingSwitch(
                            isOn: Binding(
                                get: { configured },
                                set: { on in Task { await toggleBuiltin(agentID: col.id, enable: on) } }
                            ),
                            activeColor: isMismatch ? LapwingTheme.rose : LapwingTheme.emerald,
                            disabled: busyCellKey == "builtin:\(col.id)",
                            width: 32,
                            height: 18
                        )
                        Group {
                            if isMismatch {
                                Button(model.t("mcplib.state_conflict_fix", fallback: "Mismatch · Fix")) {
                                    conflictTarget = MCPConflictTarget(
                                        name: "lapwing",
                                        agentID: col.id,
                                        agentName: col.name,
                                        isBuiltin: true,
                                        message: cellError ?? "\(col.name) already has a different \"lapwing\" MCP entry.",
                                        actualSpec: cell?.actualSpec,
                                        librarySummary: endpoint
                                    )
                                }
                                .buttonStyle(.plain)
                                .font(.system(size: 9, weight: .semibold))
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                            } else if let cellError, !cellError.isEmpty {
                                Text(model.t("mcplib.state_error", fallback: "Error"))
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                            } else if configured {
                                Text(model.t("mcplib.state_ok", fallback: "Active"))
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                            } else {
                                Color.clear
                            }
                        }
                        .frame(height: 12)
                    }
                    .frame(width: columnStore.width(for: spec))
                    .clipped()
                    .help(cellError?.isEmpty == false ? cellError! : "")
                }
            }

            Button(model.t("mcplib.details", fallback: "Details")) { showBuiltinDrawer = true }
                .buttonStyle(.plain)
                .font(.system(size: 11.5, weight: .semibold))
                .foregroundStyle(LapwingTheme.violetSoft)
                .frame(width: columnStore.width(for: actionsSpec), alignment: .trailing)
                .clipped()
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 14)
        .background(LapwingTheme.tint50(LapwingTheme.violet500, scheme).opacity(0.42))
    }

    private func userServerRow(_ row: MCPMatrixRow, cols: [TableColumnSpec], extraServerWidth: CGFloat) -> some View {
        let srv = row.server
        let serverSpec = mCol("server", in: cols)
        let actionsSpec = mCol("actions", in: cols)
        return HStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(srv.name)
                        .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    StatusPill(text: (srv.transport ?? "stdio").lowercased(), color: srv.transport == "http" ? LapwingTheme.sky : LapwingTheme.indigo)
                }
                if let desc = srv.description, !desc.isEmpty {
                    Text(desc)
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .lineLimit(1)
                } else {
                    Text(srv.transport == "http" ? (srv.url ?? "") : ([srv.command ?? ""] + (srv.args ?? [])).joined(separator: " "))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .lineLimit(1)
                }
            }
            .frame(width: columnStore.width(for: serverSpec) + extraServerWidth, alignment: .leading)
            .clipped()

            ForEach(agentColumns) { col in
                let spec = mCol("agent.\(col.id)", in: cols)
                if columnStore.isVisible(spec) {
                    let cell = row.cells?[col.id]
                    let desired = cell?.desired ?? (srv.agents?[col.id] ?? false)
                    let inSync = cell?.inSync ?? (desired == (cell?.actual ?? desired))
                    let isMismatch = cell?.isMismatch ?? false
                    let cellError = cell?.error?.trimmingCharacters(in: .whitespacesAndNewlines)
                    let libSummary = srv.transport == "http" ? srv.url : ([srv.command ?? ""] + (srv.args ?? [])).filter { !$0.isEmpty }.joined(separator: " ")
                    VStack(spacing: 2) {
                        LapwingSwitch(
                            isOn: Binding(
                                get: { desired },
                                set: { on in Task { await toggleLibraryCell(name: srv.name, agentID: col.id, agentName: col.name, enable: on, force: false, librarySummary: libSummary, actualSpec: cell?.actualSpec) } }
                            ),
                            activeColor: isMismatch ? LapwingTheme.rose : (inSync ? LapwingTheme.emerald : LapwingTheme.amber),
                            disabled: busyCellKey == "\(srv.name):\(col.id)",
                            width: 32,
                            height: 18
                        )
                        Group {
                            if isMismatch {
                                Button(model.t("mcplib.state_conflict_fix", fallback: "Mismatch · Fix")) {
                                    conflictTarget = MCPConflictTarget(
                                        name: srv.name,
                                        agentID: col.id,
                                        agentName: col.name,
                                        isBuiltin: false,
                                        message: cellError ?? "\(col.name) has a different \"\(srv.name)\" entry than the library.",
                                        actualSpec: cell?.actualSpec,
                                        librarySummary: libSummary
                                    )
                                }
                                .buttonStyle(.plain)
                                .font(.system(size: 9, weight: .semibold))
                                .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                            } else if let cellError, !cellError.isEmpty {
                                Text(model.t("mcplib.state_error", fallback: "Error"))
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                            } else if desired && !inSync {
                                Text(model.t("mcplib.state_missing", fallback: "Needs sync"))
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                            } else if desired {
                                Text(model.t("mcplib.state_ok", fallback: "Active"))
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                            } else {
                                Color.clear
                            }
                        }
                        .frame(height: 12)
                    }
                    .frame(width: columnStore.width(for: spec))
                    .clipped()
                    .help(cellError?.isEmpty == false ? cellError! : "")
                }
            }

            HStack(spacing: 6) {
                Button { openEditServer(srv) } label: {
                    Image(systemName: "pencil")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .padding(5)
                }
                .buttonStyle(.plain)
                .help(model.t("mcplib.edit", fallback: "Edit"))
                Button { deleteTarget = srv } label: {
                    Image(systemName: "trash")
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.rose)
                        .padding(5)
                }
                .buttonStyle(.plain)
                .help(model.t("mcplib.delete", fallback: "Delete"))
            }
            .frame(width: columnStore.width(for: actionsSpec), alignment: .trailing)
            .clipped()
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 12)
    }

    private func legendItem(icon: String, color: Color, text: String) -> some View {
        HStack(spacing: 5) {
            Image(systemName: icon)
                .font(.system(size: 10.5, weight: .bold))
                .foregroundStyle(LapwingTheme.labelColor(color, scheme))
            Text(text)
                .font(.system(size: 11))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    // MARK: - Built-in Details SlideOverDrawer (3-step guide + 10 snippet tabs + tools grid)

    private var builtinDetailsDrawer: some View {
        let tabs: [(key: String, label: String, hint: String, code: String)] = buildSnippets()
        let active = tabs.first(where: { $0.key == snippetTab }) ?? tabs[0]
        let toolList = toolsRich.isEmpty
            ? (model.mcpAgentStatus?.tools?.map { MCPToolRich(name: $0.name, description: $0.description) } ?? [])
            : toolsRich

        return SlideOverDrawer(width: 720, onClose: { showBuiltinDrawer = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "powerplug.fill")
                        .font(.system(size: 16))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 7) {
                            Text(model.t("mcplib.builtin_title", fallback: "Built-in MCP Server (lapwing)"))
                                .font(.system(size: 15, weight: .bold))
                            StatusPill(text: model.t("mcplib.builtin_badge", fallback: "Built-in"), color: LapwingTheme.violet500)
                        }
                        Text(model.t("multimodal.mcp_panel_desc", fallback: "Expose image, speech, transcription, music, video, and model tools over Streamable HTTP."))
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showBuiltinDrawer = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        // 3-step quick start
                        HStack(spacing: 10) {
                            stepCard("1", model.t("multimodal.mcp_step1_title", fallback: "Add media providers"), model.t("multimodal.mcp_step1_desc", fallback: "Configure OpenAI, Gemini, fal.ai, kie.ai, Replicate, or SeeAPI keys."))
                            stepCard("2", model.t("multimodal.mcp_step2_title", fallback: "Connect your agent"), model.t("multimodal.mcp_step2_desc", fallback: "Toggle in the matrix or copy one of the 10 client snippets below."))
                            stepCard("3", model.t("multimodal.mcp_step3_title", fallback: "Generate inside chat"), model.t("multimodal.mcp_step3_desc", fallback: "Ask your agent for images, voice, STT, or video — or test in Playground."))
                        }

                        // Endpoint Copy
                        LapwingCard(padding: 12, cornerRadius: 12) {
                            HStack(spacing: 10) {
                                Circle().fill(LapwingTheme.emerald).frame(width: 7, height: 7)
                                Text(endpoint)
                                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                    .textSelection(.enabled)
                                Spacer()
                                Button(model.t("multimodal.mcp_open_debugger", fallback: "Open Debugger")) {
                                    showBuiltinDrawer = false
                                    model.pendingPlaygroundMode = "mcp"
                                    model.selectedTab = .playground
                                }
                                .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.violet500))
                                Button(model.t("common.copy", fallback: "Copy URL")) {
                                    model.copyToClipboard(endpoint)
                                    showToast(.success, model.t("common.copied", fallback: "Copied MCP endpoint"))
                                }
                                .buttonStyle(SecondaryGhostButtonStyle())
                            }
                        }

                        // 10 Client Config Snippet Tabs
                        VStack(alignment: .leading, spacing: 10) {
                            HStack {
                                Text(model.t("multimodal.mcp_snippets", fallback: "Client Config Snippets"))
                                    .font(.system(size: 13, weight: .bold))
                                Spacer()
                                Text(active.hint)
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }

                            ScrollView(.horizontal, showsIndicators: false) {
                                HStack(spacing: 4) {
                                    ForEach(tabs, id: \.key) { tab in
                                        let isSel = tab.key == snippetTab
                                        Button(tab.label) { snippetTab = tab.key }
                                            .buttonStyle(.plain)
                                            .font(.system(size: 11, weight: isSel ? .semibold : .medium))
                                            .foregroundStyle(isSel ? .white : LapwingTheme.text700(scheme))
                                            .padding(.horizontal, 10)
                                            .padding(.vertical, 5)
                                            .background(RoundedRectangle(cornerRadius: 7).fill(isSel ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
                                    }
                                }
                            }

                            ZStack(alignment: .topTrailing) {
                                Text(active.code)
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(Color(hex: 0xE2E8F0))
                                    .textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .padding(14)
                                    .background(RoundedRectangle(cornerRadius: 11).fill(Color(hex: 0x0B0F16)))
                                Button {
                                    model.copyToClipboard(active.code)
                                    showToast(.success, "Copied \(active.label) snippet")
                                } label: {
                                    Label(model.t("common.copy", fallback: "Copy"), systemImage: "doc.on.doc")
                                        .font(.system(size: 10.5, weight: .semibold))
                                        .foregroundStyle(.white)
                                        .padding(.horizontal, 9)
                                        .padding(.vertical, 5)
                                        .background(RoundedRectangle(cornerRadius: 7).fill(Color.white.opacity(0.14)))
                                }
                                .buttonStyle(.plain)
                                .padding(10)
                            }
                        }

                        // Built-in Tools Grid
                        VStack(alignment: .leading, spacing: 10) {
                            HStack(spacing: 6) {
                                Image(systemName: "wrench.and.screwdriver")
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(LapwingTheme.violetSoft)
                                Text("\(model.t("multimodal.mcp_tools_title", fallback: "Built-in MCP Tools")) (\(toolList.count))")
                                    .font(.system(size: 13, weight: .bold))
                            }
                            if toolList.isEmpty {
                                Text("Tools will appear once the daemon reports /api/agents/mcp/status.")
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            } else {
                                LazyVGrid(columns: [GridItem(.flexible(), spacing: 10), GridItem(.flexible(), spacing: 10)], spacing: 10) {
                                    ForEach(toolList) { tool in
                                        VStack(alignment: .leading, spacing: 4) {
                                            Text(tool.name)
                                                .font(.system(size: 11.5, weight: .bold, design: .monospaced))
                                                .foregroundStyle(LapwingTheme.violetSoft)
                                            Text(tool.description ?? "")
                                                .font(.system(size: 11))
                                                .foregroundStyle(LapwingTheme.text700(scheme))
                                                .lineLimit(3)
                                        }
                                        .padding(11)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                    }
                                }
                            }
                        }
                    }
                    .padding(20)
                }
            }
        }
    }

    private func stepCard(_ num: String, _ title: String, _ desc: String) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Text(num)
                    .font(.system(size: 10, weight: .bold, design: .monospaced))
                    .foregroundStyle(LapwingTheme.violetSoft)
                    .frame(width: 18, height: 18)
                    .background(Circle().fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme)))
                Text(title).font(.system(size: 11.5, weight: .bold)).lineLimit(1)
            }
            Text(desc)
                .font(.system(size: 10.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .lineLimit(3)
        }
        .padding(11)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.surface(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    // MARK: - Paste MCP Config Modal

    private var pasteConfigModal: some View {
        CenteredModal(width: 560, onClose: { showPasteModal = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "doc.on.clipboard")
                        .font(.system(size: 15))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("mcplib.paste_title", fallback: "Paste MCP Config"))
                            .font(.system(size: 14.5, weight: .bold))
                        Text(model.t("mcplib.paste_hint", fallback: "Paste a JSON or TOML mcpServers snippet to import into your library."))
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showPasteModal = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                VStack(alignment: .leading, spacing: 12) {
                    TextEditor(text: $pasteText)
                        .font(.system(size: 11.5, design: .monospaced))
                        .scrollContentBackground(.hidden)
                        .padding(10)
                        .frame(height: 170)
                        .background(RoundedRectangle(cornerRadius: 10).fill(Color(hex: 0x0D1117)))
                        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    Text(model.t("mcplib.paste_enable_agents", fallback: "Enable for agents:"))
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text700(scheme))

                    LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                        ForEach(agentColumns) { col in
                            let on = pasteAgentIDs.contains(col.id)
                            Button {
                                if on { pasteAgentIDs.remove(col.id) } else { pasteAgentIDs.insert(col.id) }
                            } label: {
                                HStack(spacing: 7) {
                                    LapwingCheckbox(checked: Binding(
                                        get: { on },
                                        set: { val in
                                            if val { pasteAgentIDs.insert(col.id) } else { pasteAgentIDs.remove(col.id) }
                                        }
                                    ))
                                    Text(col.name).font(.system(size: 11.5, weight: .medium)).lineLimit(1)
                                    Spacer()
                                }
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
                .padding(20)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Spacer()
                    Button(model.t("mcplib.cancel", fallback: "Cancel")) { showPasteModal = false }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Button(pasteImporting ? model.t("common.loading", fallback: "Importing…") : model.t("mcplib.paste_btn", fallback: "Import")) {
                        Task { await importPastedConfig() }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(pasteImporting || pasteText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    // MARK: - Add / Edit Server Drawer (2 tabs: Manual / Templates, Search Official Registry)

    private var serverEditorDrawer: some View {
        SlideOverDrawer(width: 600, onClose: { showServerDrawer = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: editingServerName == nil ? "plus.circle.fill" : "pencil.circle.fill")
                        .font(.system(size: 16))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    Text(editingServerName == nil ? model.t("mcplib.form_add_title", fallback: "Add MCP Server") : model.t("mcplib.form_edit_title", fallback: "Edit \(editingServerName!)"))
                        .font(.system(size: 15, weight: .bold))
                    Spacer()
                    Button { showServerDrawer = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                // 2 Tabs
                HStack(spacing: 4) {
                    drawerTabBtn("manual", model.t("mcplib.tab_templates", fallback: "Manual / Templates"))
                    drawerTabBtn("registry", model.t("mcplib.tab_registry", fallback: "Search Official Registry"))
                }
                .padding(3)
                .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                .padding(.horizontal, 20)
                .padding(.vertical, 12)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    if drawerTab == "manual" {
                        manualServerForm
                    } else {
                        registrySearchPane
                    }
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Button(model.t("mcplib.cancel", fallback: "Cancel")) { showServerDrawer = false }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Spacer()
                    if drawerTab == "manual" {
                        Button(savingServer ? model.t("common.saving", fallback: "Saving…") : model.t("mcplib.save", fallback: "Save Server")) {
                            Task { await saveServer() }
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .disabled(savingServer || srvName.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func drawerTabBtn(_ id: String, _ title: String) -> some View {
        let active = drawerTab == id
        return Button(title) { drawerTab = id }
            .buttonStyle(.plain)
            .font(.system(size: 12, weight: active ? .semibold : .medium))
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .frame(maxWidth: .infinity)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.violet : Color.clear))
    }

    private var manualServerForm: some View {
        VStack(alignment: .leading, spacing: 14) {
            if !templates.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    Text(model.t("mcplib.templates_label", fallback: "Templates")).font(.system(size: 11.5, weight: .semibold)).foregroundStyle(LapwingTheme.text700(scheme))
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(templates) { tpl in
                                Button(tpl.title ?? tpl.name ?? tpl.id) {
                                    srvName = tpl.name ?? tpl.id
                                    srvTransport = tpl.transport ?? "stdio"
                                    srvCommand = tpl.command ?? ""
                                    srvArgsText = (tpl.args ?? []).joined(separator: "\n")
                                    srvEnvText = (tpl.env ?? [:]).map { "\($0.key)=\($0.value)" }.joined(separator: "\n")
                                    srvURL = tpl.url ?? ""
                                    srvHeadersText = (tpl.headers ?? [:]).map { "\($0.key): \($0.value)" }.joined(separator: "\n")
                                    srvDesc = tpl.description ?? ""
                                }
                                .buttonStyle(.plain)
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                            }
                        }
                    }
                }
            }

            labeledField(model.t("mcplib.f_name", fallback: "Name"), placeholder: "e.g. filesystem", text: $srvName, mono: true, disabled: editingServerName != nil)

            VStack(alignment: .leading, spacing: 6) {
                Text(model.t("mcplib.f_transport", fallback: "Transport")).font(.system(size: 11.5, weight: .semibold))
                HStack(spacing: 4) {
                    ForEach(["stdio", "http"], id: \.self) { t in
                        let active = srvTransport == t
                        Button(t) { srvTransport = t }
                            .buttonStyle(.plain)
                            .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                            .padding(.horizontal, 16)
                            .padding(.vertical, 6)
                            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(active ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1))
                    }
                }
            }

            if srvTransport == "stdio" {
                labeledField(model.t("mcplib.f_command", fallback: "Command"), placeholder: "npx", text: $srvCommand, mono: true)
                labeledTextArea(model.t("mcplib.f_args", fallback: "Args (one per line)"), text: $srvArgsText, height: 68)
                labeledTextArea(model.t("mcplib.f_env", fallback: "Env (KEY=VALUE per line)"), text: $srvEnvText, height: 68)
            } else {
                labeledField(model.t("mcplib.f_url", fallback: "URL"), placeholder: "https://example.com/mcp", text: $srvURL, mono: true)
                labeledTextArea(model.t("mcplib.f_headers", fallback: "Headers (Key: Value per line)"), text: $srvHeadersText, height: 68)
            }

            labeledField(model.t("mcplib.f_desc", fallback: "Description"), placeholder: "Optional summary", text: $srvDesc, mono: false)

            VStack(alignment: .leading, spacing: 6) {
                Text(model.t("mcplib.f_agents", fallback: "Target Agents")).font(.system(size: 11.5, weight: .semibold))
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 120), spacing: 6)], spacing: 6) {
                    ForEach(agentColumns) { col in
                        let on = srvAgents.contains(col.id)
                        Button {
                            if on { srvAgents.remove(col.id) } else { srvAgents.insert(col.id) }
                        } label: {
                            Text(col.name)
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(on ? .white : LapwingTheme.text700(scheme))
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 6)
                                .background(RoundedRectangle(cornerRadius: 8).fill(on ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(on ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1))
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
        .padding(20)
    }

    private var registrySearchPane: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                TextField(model.t("mcplib.registry_placeholder", fallback: "Search official MCP registry (e.g. github, postgres, brave)..."), text: $regQuery)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                    .padding(9)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    .onSubmit { Task { await searchRegistry() } }
                Button(regLoading ? model.t("common.loading", fallback: "Searching…") : model.t("mcplib.registry_search_btn", fallback: "Search")) {
                    Task { await searchRegistry() }
                }
                .buttonStyle(PrimaryVioletButtonStyle())
                .disabled(regLoading || regQuery.trimmingCharacters(in: .whitespaces).isEmpty)
            }

            if regHits.isEmpty {
                Text(model.t("mcplib.registry_empty", fallback: "Enter a keyword to search the official MCP registry."))
                    .font(.system(size: 12))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .padding(.vertical, 20)
                    .frame(maxWidth: .infinity)
            } else {
                ForEach(regHits) { hit in
                    HStack(alignment: .top, spacing: 10) {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 6) {
                                Text(hit.title ?? hit.suggestedName ?? hit.registryName ?? "server")
                                    .font(.system(size: 12.5, weight: .bold))
                                if let t = hit.transport { StatusPill(text: t, color: LapwingTheme.sky) }
                                if let v = hit.version { Text(v).font(.system(size: 10, design: .monospaced)).foregroundStyle(LapwingTheme.mutedText(scheme)) }
                            }
                            if let desc = hit.description, !desc.isEmpty {
                                Text(desc).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme)).lineLimit(2)
                            }
                        }
                        Spacer()
                        Button(model.t("mcplib.registry_use", fallback: "Use & Fill")) {
                            srvName = hit.suggestedName ?? hit.registryName ?? ""
                            srvTransport = hit.transport ?? "stdio"
                            srvCommand = hit.command ?? ""
                            srvArgsText = (hit.args ?? []).joined(separator: "\n")
                            srvEnvText = (hit.env ?? [:]).map { "\($0.key)=\($0.value)" }.joined(separator: "\n")
                            srvURL = hit.url ?? ""
                            srvHeadersText = (hit.headers ?? [:]).map { "\($0.key): \($0.value)" }.joined(separator: "\n")
                            srvDesc = hit.description ?? ""
                            drawerTab = "manual"
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.violet500))
                    }
                    .padding(12)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
            }
        }
        .padding(20)
    }

    private func labeledField(_ label: String, placeholder: String, text: Binding<String>, mono: Bool, disabled: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label).font(.system(size: 11.5, weight: .semibold))
            TextField(placeholder, text: text)
                .textFieldStyle(.plain)
                .font(.system(size: 12, design: mono ? .monospaced : .default))
                .disabled(disabled)
                .padding(9)
                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme).opacity(disabled ? 0.6 : 1.0)))
                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                .opacity(disabled ? 0.72 : 1.0)
        }
    }

    private func conflictResolutionModal(_ conflict: MCPConflictTarget) -> some View {
        let actualSummary: String? = {
            guard let spec = conflict.actualSpec else { return nil }
            if spec.transport == "http", let u = spec.url, !u.isEmpty { return u }
            let cmd = ([spec.command ?? ""] + (spec.args ?? [])).filter { !$0.isEmpty }.joined(separator: " ")
            return cmd.isEmpty ? spec.url : cmd
        }()
        return CenteredModal(width: 480, onClose: { conflictTarget = nil }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 16))
                        .foregroundStyle(LapwingTheme.rose)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("mcplib.conflict_title", fallback: "MCP Config Conflict"))
                            .font(.system(size: 14.5, weight: .bold))
                        Text("\(conflict.name) · \(conflict.agentName)")
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { conflictTarget = nil } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                VStack(alignment: .leading, spacing: 12) {
                    Text(conflict.message)
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .fixedSize(horizontal: false, vertical: true)

                    if let lib = conflict.librarySummary, !lib.isEmpty {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(model.t("mcplib.conflict_library", fallback: "Library definition"))
                                .font(.system(size: 10.5, weight: .bold))
                                .foregroundStyle(LapwingTheme.violetSoft)
                            Text(lib)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .textSelection(.enabled)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }

                    if let act = actualSummary, !act.isEmpty {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(model.t("mcplib.conflict_agent", fallback: "Current entry in \(conflict.agentName)"))
                                .font(.system(size: 10.5, weight: .bold))
                                .foregroundStyle(LapwingTheme.amber)
                            Text(act)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .textSelection(.enabled)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                }
                .padding(20)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack(spacing: 8) {
                    Button(model.t("mcplib.cancel", fallback: "Cancel")) { conflictTarget = nil }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Spacer()
                    if !conflict.isBuiltin {
                        Button(model.t("mcplib.conflict_keep_agent", fallback: "Keep agent")) {
                            let target = conflict
                            conflictTarget = nil
                            Task { await resolveConflict(name: target.name, agentID: target.agentID, prefer: "agent") }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.amber))
                        .disabled(resolvingConflict)
                    }
                    Button(model.t("mcplib.conflict_keep_library", fallback: "Use library")) {
                        let target = conflict
                        conflictTarget = nil
                        Task { await resolveConflict(name: target.name, agentID: target.agentID, prefer: "library") }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(resolvingConflict)
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func labeledTextArea(_ label: String, text: Binding<String>, height: CGFloat) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label).font(.system(size: 11.5, weight: .semibold))
            TextEditor(text: text)
                .font(.system(size: 11.5, design: .monospaced))
                .scrollContentBackground(.hidden)
                .padding(6)
                .frame(height: height)
                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
    }

    // MARK: - 10 Client Config Snippets

    private func buildSnippets() -> [(key: String, label: String, hint: String, code: String)] {
        let authJSON = hasAPIKey ? ",\n        \"headers\": { \"Authorization\": \"Bearer <YOUR_LAPWING_API_KEY>\" }" : ""
        let authTOML = hasAPIKey ? "\n\n[mcp_servers.lapwing.http_headers]\nAuthorization = \"Bearer <YOUR_LAPWING_API_KEY>\"" : ""
        let authYAML = hasAPIKey ? "\n    headers:\n      Authorization: \"Bearer <YOUR_LAPWING_API_KEY>\"" : ""
        let stdioArgs = hasAPIKey ? "[\"mcp\", \"--url\", \"\(endpoint)\", \"--api-key\", \"<YOUR_LAPWING_API_KEY>\"]" : "[\"mcp\", \"--url\", \"\(endpoint)\"]"

        return [
            ("claude", "Claude Code", "~/.claude.json", """
            {
              "mcpServers": {
                "lapwing": {
                  "type": "http",
                  "url": "\(endpoint)"\(authJSON)
                }
              }
            }
            """),
            ("codex", "Codex", "~/.codex/config.toml", """
            [mcp_servers.lapwing]
            url = "\(endpoint)"\(authTOML)
            """),
            ("opencode", "OpenCode", "~/.config/opencode/opencode.json", """
            {
              "mcp": {
                "lapwing": {
                  "type": "remote",
                  "url": "\(endpoint)",
                  "enabled": true\(authJSON)
                }
              }
            }
            """),
            ("agy", "Antigravity CLI", "~/.gemini/config/mcp_config.json", """
            {
              "mcpServers": {
                "lapwing": {
                  "serverUrl": "\(endpoint)"\(authJSON)
                }
              }
            }
            """),
            ("pi", "Pi", "~/.pi/agent/mcp.json", """
            {
              "mcpServers": {
                "lapwing": {
                  "url": "\(endpoint)"\(authJSON)
                }
              }
            }
            """),
            ("openclaw", "OpenClaw", "~/.openclaw/openclaw.json", """
            {
              "mcp": {
                "servers": {
                  "lapwing": {
                    "url": "\(endpoint)",
                    "transport": "streamable-http"\(authJSON)
                  }
                }
              }
            }
            """),
            ("hermes", "Hermes", "~/.hermes/config.yaml", """
            mcp_servers:
              lapwing:
                url: "\(endpoint)"\(authYAML)
            """),
            ("cursor", "Cursor", ".cursor/mcp.json", """
            {
              "mcpServers": {
                "lapwing": {
                  "url": "\(endpoint)"\(authJSON)
                }
              }
            }
            """),
            ("desktop", "Claude Desktop", "claude_desktop_config.json", """
            {
              "mcpServers": {
                "lapwing": {
                  "type": "http",
                  "url": "\(endpoint)"\(authJSON)
                }
              }
            }
            """),
            ("stdio", "stdio (CLI)", "lapwing mcp", """
            {
              "mcpServers": {
                "lapwing": {
                  "command": "lapwing",
                  "args": \(stdioArgs)
                }
              }
            }
            """),
        ]
    }

    // MARK: - Networking

    private func makeRequest(method: String, path: String, query: [URLQueryItem] = [], body: Any? = nil) throws -> URLRequest {
        var comps = URLComponents(url: model.admin.baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)
        if !query.isEmpty { comps?.queryItems = query }
        var req = URLRequest(url: comps?.url ?? model.admin.baseURL.appendingPathComponent(path))
        req.httpMethod = method
        req.timeoutInterval = 20
        if let tok = model.admin.readAdminToken() {
            req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token")
        }
        if let body {
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        return req
    }

    private func loadAll() async {
        await model.fetchMCP(reportError: false)
        if let req = try? makeRequest(method: "GET", path: "/api/mcp/library"),
           let (data, _) = try? await URLSession.shared.data(for: req),
           let decoded = try? JSONDecoder().decode(MCPMatrixViewDTO.self, from: data) {
            matrix = decoded
        }
        if let req = try? makeRequest(method: "GET", path: "/api/mcp/templates"),
           let (data, _) = try? await URLSession.shared.data(for: req) {
            struct Wrap: Codable { let templates: [MCPTemplateDTO]? }
            templates = (try? JSONDecoder().decode(Wrap.self, from: data).templates) ?? []
        }
        if let req = try? makeRequest(method: "GET", path: "/api/agents/mcp/status"),
           let (data, _) = try? await URLSession.shared.data(for: req) {
            struct Wrap: Codable { let tools: [MCPToolRich]? }
            toolsRich = (try? JSONDecoder().decode(Wrap.self, from: data).tools) ?? []
        }
    }

    private func toggleBuiltin(agentID: String, enable: Bool) async {
        busyCellKey = "builtin:\(agentID)"
        defer { busyCellKey = nil }
        do {
            if enable {
                _ = try await model.admin.applyMCPAgent(agentID: agentID)
                showToast(.success, model.t("mcplib.toast_written", fallback: "Connected built-in MCP to \(agentID)").replacingOccurrences(of: "{{agent}}", with: agentID))
            } else {
                _ = try await model.admin.removeMCPAgent(agentID: agentID)
                showToast(.success, model.t("mcplib.toast_removed", fallback: "Removed built-in MCP from \(agentID)").replacingOccurrences(of: "{{agent}}", with: agentID))
            }
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func toggleLibraryCell(
        name: String,
        agentID: String,
        agentName: String,
        enable: Bool,
        force: Bool,
        librarySummary: String?,
        actualSpec: MCPAgentSpecPreviewDTO?
    ) async {
        busyCellKey = "\(name):\(agentID)"
        defer { busyCellKey = nil }
        do {
            let req = try makeRequest(method: "POST", path: "/api/mcp/library/toggle", body: [
                "name": name, "agent_id": agentID, "enabled": enable, "force": force
            ])
            let (data, resp) = try await URLSession.shared.data(for: req)
            if let http = resp as? HTTPURLResponse {
                if (200..<300).contains(http.statusCode) {
                    await loadAll()
                } else if http.statusCode == 409 {
                    let msg = parseAPIError(from: data) ?? "\(agentName) already has a \"\(name)\" entry with different settings."
                    conflictTarget = MCPConflictTarget(
                        name: name,
                        agentID: agentID,
                        agentName: agentName,
                        isBuiltin: name.lowercased() == "lapwing",
                        message: msg,
                        actualSpec: actualSpec,
                        librarySummary: librarySummary
                    )
                } else {
                    let msg = parseAPIError(from: data) ?? "Failed to update \(name) for \(agentName)"
                    showToast(.error, msg)
                }
            } else {
                showToast(.error, "Failed to update \(name) for \(agentName)")
            }
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func resolveConflict(name: String, agentID: String, prefer: String) async {
        resolvingConflict = true
        busyCellKey = "\(name):\(agentID)"
        defer {
            resolvingConflict = false
            busyCellKey = nil
        }
        do {
            let req = try makeRequest(method: "POST", path: "/api/mcp/library/resolve", body: [
                "name": name, "agent_id": agentID, "prefer": prefer
            ])
            let (data, resp) = try await URLSession.shared.data(for: req)
            if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
                showToast(.error, parseAPIError(from: data) ?? "Failed to resolve conflict for \(name)")
                return
            }
            showToast(.success, model.t("mcplib.toast_resolved", fallback: "Resolved conflict for \(name) (\(prefer))").replacingOccurrences(of: "{{agent}}", with: agentID))
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func parseAPIError(from data: Data) -> String? {
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            let raw = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines)
            return raw?.isEmpty == false ? raw : nil
        }
        if let msg = obj["message"] as? String, !msg.isEmpty { return msg }
        if let err = obj["error"] as? String, !err.isEmpty { return err }
        if let nested = obj["error"] as? [String: Any], let msg = nested["message"] as? String, !msg.isEmpty { return msg }
        return nil
    }

    private func addHubServer() async {
        do {
            let res = try await model.admin.addMCPHubToLibrary()
            let existed = res["existed"]?.stringValue == "true"
            showToast(.success, existed ? "MCP Hub is already in the library" : "Added lapwing-hub to MCP library")
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func syncAll() async {
        syncingAll = true
        defer { syncingAll = false }
        do {
            _ = try await model.admin.syncMCPLibrary()
            showToast(.success, "Synced MCP servers")
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func importPastedConfig() async {
        pasteImporting = true
        defer { pasteImporting = false }
        do {
            let req = try makeRequest(method: "POST", path: "/api/mcp/library/import", body: [
                "text": pasteText,
                "agents": Array(pasteAgentIDs)
            ])
            let (data, resp) = try await URLSession.shared.data(for: req)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                showToast(.error, String(data: data, encoding: .utf8) ?? "Import failed")
                return
            }
            showPasteModal = false
            showToast(.success, "Imported MCP configuration")
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func openAddServer() {
        editingServerName = nil
        drawerTab = "manual"
        srvName = ""
        srvTransport = "stdio"
        srvCommand = ""
        srvArgsText = ""
        srvEnvText = ""
        srvURL = ""
        srvHeadersText = ""
        srvDesc = ""
        srvAgents = Set(agentColumns.filter { $0.detected == true }.map(\.id))
        showServerDrawer = true
    }

    private func openEditServer(_ srv: MCPMatrixServerSpec) {
        editingServerName = srv.name
        drawerTab = "manual"
        srvName = srv.name
        srvTransport = srv.transport ?? "stdio"
        srvCommand = srv.command ?? ""
        srvArgsText = (srv.args ?? []).joined(separator: "\n")
        srvEnvText = (srv.env ?? [:]).map { "\($0.key)=\($0.value)" }.joined(separator: "\n")
        srvURL = srv.url ?? ""
        srvHeadersText = (srv.headers ?? [:]).map { "\($0.key): \($0.value)" }.joined(separator: "\n")
        srvDesc = srv.description ?? ""
        srvAgents = Set((srv.agents ?? [:]).filter { $0.value }.map(\.key))
        showServerDrawer = true
    }

    private func parseKV(_ text: String, separator: Character = "=") -> [String: String] {
        var out: [String: String] = [:]
        for line in text.split(separator: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty, let idx = trimmed.firstIndex(of: separator) else { continue }
            let k = String(trimmed[..<idx]).trimmingCharacters(in: .whitespaces)
            let v = String(trimmed[trimmed.index(after: idx)...]).trimmingCharacters(in: .whitespaces)
            if !k.isEmpty { out[k] = v }
        }
        return out
    }

    private func saveServer() async {
        savingServer = true
        defer { savingServer = false }
        var agentsMap: [String: Bool] = [:]
        for col in agentColumns {
            agentsMap[col.id] = srvAgents.contains(col.id)
        }
        var payload: [String: Any] = [
            "name": srvName.trimmingCharacters(in: .whitespaces),
            "transport": srvTransport,
            "description": srvDesc,
            "agents": agentsMap
        ]
        if srvTransport == "stdio" {
            payload["command"] = srvCommand.trimmingCharacters(in: .whitespaces)
            payload["args"] = srvArgsText.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
            let env = parseKV(srvEnvText, separator: "=")
            if !env.isEmpty { payload["env"] = env }
        } else {
            payload["url"] = srvURL.trimmingCharacters(in: .whitespaces)
            let headers = parseKV(srvHeadersText, separator: ":")
            if !headers.isEmpty { payload["headers"] = headers }
        }
        do {
            _ = try await model.admin.upsertMCPLibraryServer(payload)
            showServerDrawer = false
            showToast(.success, model.t("mcplib.toast_saved", fallback: "Saved \(srvName)").replacingOccurrences(of: "{{name}}", with: srvName))
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func deleteServer(_ name: String) async {
        do {
            let req = try makeRequest(method: "POST", path: "/api/mcp/library/delete", body: ["name": name])
            _ = try await URLSession.shared.data(for: req)
            showToast(.success, model.t("mcplib.toast_deleted", fallback: "Deleted \(name)").replacingOccurrences(of: "{{name}}", with: name))
            await loadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func searchRegistry() async {
        regLoading = true
        defer { regLoading = false }
        do {
            let req = try makeRequest(method: "GET", path: "/api/mcp/registry/search", query: [
                URLQueryItem(name: "q", value: regQuery),
                URLQueryItem(name: "limit", value: "20")
            ])
            let (data, _) = try await URLSession.shared.data(for: req)
            struct Wrap: Codable { let servers: [MCPRegistryHitDTO]? }
            regHits = (try? JSONDecoder().decode(Wrap.self, from: data).servers) ?? []
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func showToast(_ kind: ToastPillView.Kind, _ text: String) {
        toast = (kind, text)
        Task {
            try? await Task.sleep(nanoseconds: 3_000_000_000)
            if toast?.text == text { toast = nil }
        }
    }
}
