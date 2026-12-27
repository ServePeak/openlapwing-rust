import AppKit
import Foundation
import LapwingClient
import SwiftUI

// MARK: - Rich DTOs for /api/agents/config-only (local helper, no changes to LapwingClient)

private struct AgyConfigInspection: Codable, Sendable {
    var agentID: String?
    var authMode: String?
    var hasAPIKey: Bool?
    var hasOAuthCreds: Bool?
    var maskedAPIKey: String?
    var model: String?
    var googleProject: String?
    var googleRegion: String?
    var vertexProject: String?
    var vertexRegion: String?
    var configPath: String?
    var settingsPath: String?
    var envPath: String?
    var backupExists: Bool?

    enum CodingKeys: String, CodingKey {
        case model
        case agentID = "agent_id"
        case authMode = "auth_mode"
        case hasAPIKey = "has_api_key"
        case hasOAuthCreds = "has_oauth_creds"
        case maskedAPIKey = "masked_api_key"
        case googleProject = "google_project"
        case googleRegion = "google_region"
        case vertexProject = "vertex_project"
        case vertexRegion = "vertex_region"
        case configPath = "config_path"
        case settingsPath = "settings_path"
        case envPath = "env_path"
        case backupExists = "backup_exists"
    }
}

private enum AgentModeChoice: String {
    case gateway
    case direct
}

struct AgentsView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    @State private var busyAgent: String?
    @State private var selectedModes: [String: AgentModeChoice] = [:]
    @State private var selectedModels: [String: String] = [:]
    @State private var selectedProviders: [String: String] = [:]
    @State private var expandNotInstalled = true
    @State private var toast: (kind: ToastPillView.Kind, text: String)?

    // Modals & Drawers
    @State private var showHelpModal = false
    @State private var restoreTarget: AgentInfo?
    @State private var pickerTarget: AgentPickerTarget?
    @State private var showAgyCredsModal = false
    @State private var agyInspection: AgyConfigInspection?
    @State private var agyAuthMode = "oauth-personal"
    @State private var agyAPIKey = ""
    @State private var agyProject = ""
    @State private var agyRegion = "us-central1"
    @State private var agyModel = "gemini-2.5-pro"
    @State private var agySaving = false

    // Custom AI Agent Setup
    @State private var customModel = "auto"
    @State private var checkingProtocols = false
    @State private var protocolCheck: ProtocolCheckResponse?
    @State private var showPromptDrawer = false
    @State private var promptLang = "EN"
    @State private var promptIncludeKey = false
    @State private var plainGatewayKey = ""
    @State private var loadingGatewayKey = false

    private struct AgentPickerTarget: Identifiable {
        let id: String
        let title: String
        let currentModel: String
        let isCustomSetup: Bool
    }

    private var gatewayPort: String {
        model.health?.listenPort ?? model.health?.port ?? model.config?.config.port ?? "8399"
    }

    private var gatewayBaseURL: String {
        "http://127.0.0.1:\(gatewayPort)"
    }

    private var installedAgents: [AgentInfo] {
        model.agents.filter { ($0.cliInstalled ?? false) || $0.status == "configured" || ($0.backupExists ?? false) }
    }

    private var notInstalledAgents: [AgentInfo] {
        model.agents.filter { !(($0.cliInstalled ?? false) || $0.status == "configured" || ($0.backupExists ?? false)) }
    }

    private var activeAgentCount: Int {
        installedAgents.filter { isAgentConnected($0) }.count
    }

    private var builtinMCPEnabled: Bool {
        if let agents = model.mcpAgentStatus?.agents {
            return agents.contains { $0.configured == true }
        }
        return false
    }

    private var builtinSkillEnabled: Bool {
        guard let skills = model.skillsView?.skills else { return false }
        return skills.contains { skill in
            guard skill.builtin == true, let cells = skill.cells else { return false }
            return cells.values.contains { $0.present == true && $0.broken != true }
        }
    }

    private var gatewayHasAPIKey: Bool {
        !(model.config?.config.apiKey?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "").isEmpty
    }

    var body: some View {
        ZStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    headerRow
                    multimodalExtensionsStrip
                    installedSection
                    if !notInstalledAgents.isEmpty {
                        notInstalledSection
                    }
                    customSetupCard
                }
                .padding(24)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            // Overlays
            if showHelpModal {
                helpModal
            }
            if let target = restoreTarget {
                CenteredModal(width: 440, onClose: { restoreTarget = nil }) {
                    ConfirmDialogView(
                        title: model.t("agents.restore_modal_title", fallback: "Restore \(target.name) Configuration").replacingOccurrences(of: "{{name}}", with: target.name),
                        subtitle: target.configPath.map(LapwingTheme.shortenHomePath),
                        description: model.t("agents.restore_confirm_backup_desc", fallback: "This will disconnect \(target.name) from OpenLapwing and restore the original backed-up configuration file (preserving any plugins, hooks, or MCP entries).").replacingOccurrences(of: "{{name}}", with: target.name),
                        icon: "arrow.uturn.backward.circle.fill",
                        confirmLabel: model.t("agents.btn_restore_backup", fallback: "Restore Backup"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .warning,
                        loading: busyAgent == target.id,
                        onConfirm: {
                            let id = target.id
                            restoreTarget = nil
                            Task { await performRestore(id) }
                        },
                        onCancel: { restoreTarget = nil }
                    )
                }
            }
            if let pt = pickerTarget {
                ModelPickerModalView(
                    title: pt.title,
                    subtitle: pt.isCustomSetup ? model.t("agents.custom_prompt_drawer_subtitle", fallback: "Choose the default model embedded in the setup prompt and protocol check.") : model.t("agents.select_gateway_model_desc", fallback: "Choose the model routed for this agent."),
                    currentModel: pt.currentModel,
                    allowAuto: true,
                    allowCustomModel: true,
                    onSelect: { chosen, _ in
                        if pt.isCustomSetup {
                            customModel = chosen
                        } else {
                            selectedModels[pt.id] = chosen
                        }
                    },
                    onClose: { pickerTarget = nil }
                )
            }
            if showAgyCredsModal {
                agyCredentialsModal
            }
            if showPromptDrawer {
                customPromptDrawer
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
            syncLocalAgentDefaults()
            Task {
                async let ag: Void = model.fetchAgents(reportError: false)
                async let mc: Void = model.fetchMCP(reportError: false)
                async let sk: Void = model.fetchSkills(reportError: false)
                _ = await (ag, mc, sk)
                syncLocalAgentDefaults()
            }
        }
        .onChange(of: model.agents) { _, _ in syncLocalAgentDefaults() }
        .onChange(of: model.config?.config.providers) { _, _ in syncLocalAgentDefaults() }
        .onChange(of: model.config?.config.activeProviders) { _, _ in syncLocalAgentDefaults() }
        .onChange(of: model.config?.config.apiKey) { _, _ in plainGatewayKey = "" }
        .onChange(of: promptIncludeKey) { _, enabled in
            if enabled && gatewayHasAPIKey {
                Task { _ = await fetchPlainGatewayKey() }
            }
        }
        .onChange(of: showPromptDrawer) { _, open in
            if open && promptIncludeKey && gatewayHasAPIKey {
                Task { _ = await fetchPlainGatewayKey() }
            }
        }
    }

    // MARK: - Header

    private var headerRow: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 10) {
                    Text(model.t("agents.title", fallback: "Agent Integrations"))
                        .font(.system(size: 24, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))

                    HStack(spacing: 6) {
                        Text(model.t("agents.stats_installed", fallback: "\(installedAgents.count) installed").replacingOccurrences(of: "{{count}}", with: "\(installedAgents.count)"))
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        Text("·")
                            .font(.system(size: 11, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        Text(model.t("agents.stats_active", fallback: "\(activeAgentCount) active").replacingOccurrences(of: "{{count}}", with: "\(activeAgentCount)"))
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(Capsule().fill(LapwingTheme.surface(scheme)))
                    .overlay(Capsule().strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }

                Text(model.t("agents.subtitle", fallback: "Local gateway takeover & protocol-matched direct mode for CLI agents, plus Google OAuth & official credential management for Antigravity CLI (agy)"))
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }

            Spacer()

            HStack(spacing: 8) {
                Button {
                    Task {
                        await model.fetchAgents()
                        showToast(.success, model.t("common.success", fallback: "Agent status refreshed"))
                    }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .frame(width: 34, height: 34)
                        .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
                .buttonStyle(.plain)
                .help(model.t("agents.tip_refresh", fallback: "Refresh agents"))

                Button { showHelpModal = true } label: {
                    Image(systemName: "questionmark.circle")
                        .font(.system(size: 14, weight: .medium))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .frame(width: 34, height: 34)
                        .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
                .buttonStyle(.plain)
                .help(model.t("agents.how_to_use", fallback: "How to Use"))
            }
        }
    }

    // MARK: - Multimodal Extensions Strip

    private var multimodalExtensionsStrip: some View {
        LapwingCard(padding: 13, cornerRadius: 14, fillColor: LapwingTheme.panel(scheme)) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Image(systemName: "sparkles")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    Text(model.t("agents.multimodal_ext_title", fallback: "Multimodal Extensions"))
                        .font(.system(size: 12.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text(model.t("agents.multimodal_ext_desc", fallback: "Chat model pickers exclude multimodal models. Enable the built-in MCP or Skill to let agents generate images, speech, STT, music, and video."))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .lineLimit(1)
                    Spacer()
                }

                HStack(spacing: 10) {
                    extensionPill(
                        icon: "powerplug",
                        label: model.t("multimodal.open_mcp_btn", fallback: "Built-in MCP"),
                        isOn: builtinMCPEnabled
                    ) {
                        model.selectedTab = .mcp
                    }

                    extensionPill(
                        icon: "sparkles",
                        label: model.t("multimodal.open_skills_btn", fallback: "Built-in Skill"),
                        isOn: builtinSkillEnabled
                    ) {
                        model.selectedTab = .skills
                    }

                    Spacer()
                }
            }
        }
    }

    private func extensionPill(icon: String, label: String, isOn: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 7) {
                Image(systemName: icon)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(isOn ? LapwingTheme.labelColor(LapwingTheme.emerald, scheme) : LapwingTheme.text700(scheme))
                Text(label)
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(isOn ? "On" : model.t("agents.multimodal_ext_off", fallback: "Off"))
                    .font(.system(size: 10.5, weight: .bold))
                    .foregroundStyle(isOn ? LapwingTheme.labelColor(LapwingTheme.emerald, scheme) : LapwingTheme.mutedText(scheme))
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1.5)
                    .background(Capsule().fill(isOn ? LapwingTheme.tint100(LapwingTheme.emerald, scheme) : LapwingTheme.slate100(scheme)))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5.5)
            .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(LapwingTheme.surface(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(isOn ? LapwingTheme.tint200(LapwingTheme.emerald, scheme) : LapwingTheme.border(scheme), lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Installed Agents Section

    private var installedSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Image(systemName: "sparkles")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    Text(model.t("agents.section_proxy_title", fallback: "LOCAL GATEWAY TAKEOVER & PROTOCOL-MATCHED DIRECT MODE").uppercased())
                        .font(.system(size: 11.5, weight: .bold))
                        .tracking(0.4)
                        .foregroundStyle(LapwingTheme.text700(scheme))
                    Button { showHelpModal = true } label: {
                        Image(systemName: "questionmark.circle")
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .buttonStyle(.plain)
                }
                Text(model.t("agents.section_proxy_detail", fallback: "Switch to Direct Mode (bypassing the local gateway) when upstream wire protocol matches the agent; cross-protocol routing (e.g. Codex / OpenCode -> GCP / AI Studio) runs through the local gateway"))
                    .font(.system(size: 11.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }

            if installedAgents.isEmpty {
                LapwingCard(padding: 22, cornerRadius: 14) {
                    HStack(spacing: 12) {
                        Image(systemName: "terminal")
                            .font(.system(size: 20))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        VStack(alignment: .leading, spacing: 2) {
                            Text(model.t("agents.empty_installed_hint", fallback: "No installed coding agent CLIs detected yet."))
                                .font(.system(size: 13, weight: .semibold))
                            if let err = model.endpointErrors["agents"] {
                                Text(err).font(.system(size: 11.5)).foregroundStyle(LapwingTheme.amber)
                            } else {
                                Text("Install any supported agent below, then click Refresh to auto-detect.")
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                        }
                        Spacer()
                    }
                }
            } else {
                LazyVStack(spacing: 10) {
                    ForEach(installedAgents) { agent in
                        installedAgentCard(agent)
                    }
                }
            }
        }
    }

    private func installedAgentCard(_ agent: AgentInfo) -> some View {
        let connected = isAgentConnected(agent)
        let isGatewayActive = agent.activeMode == "gateway"
        let isDirectActive = agent.activeMode == "direct_provider"
        let chosenMode = selectedModes[agent.id] ?? (isDirectActive ? .direct : .gateway)
        let chosenModel = selectedModels[agent.id] ?? (agent.activeModel?.isEmpty == false ? agent.activeModel! : "auto")
        let isAgy = agent.id == "agy" || agent.id == "antigravity"
        let compatibleProviders = compatibleDirectProviders(for: agent.id)
        let chosenProvider: String = {
            if let sel = selectedProviders[agent.id], compatibleProviders.contains(where: { $0.name == sel }) {
                return sel
            }
            if let active = agent.activeProvider, compatibleProviders.contains(where: { $0.name == active }) {
                return active
            }
            return compatibleProviders.first?.name ?? ""
        }()
        let needsSwitch = connected && (
            (isGatewayActive && chosenMode == .direct)
            || (isDirectActive && chosenMode == .gateway)
            || (isDirectActive && chosenMode == .direct && !chosenProvider.isEmpty && chosenProvider != (agent.activeProvider ?? ""))
        )

        return LapwingCard(padding: 14, cornerRadius: 14) {
            HStack(spacing: 14) {
                ProviderGlyph(name: agent.name, type: agent.id, size: 38)

                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 7) {
                        Text(agent.name)
                            .font(.system(size: 13.5, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))

                        if connected {
                            StatusPill(
                                text: isDirectActive ? model.t("overview.agent_direct", fallback: "Direct") : model.t("agents.status_configured", fallback: "Connected"),
                                color: isDirectActive ? LapwingTheme.sky : LapwingTheme.emerald,
                                dot: true
                            )
                        } else if agent.authConfigured == true, let authMode = agent.authMode, !authMode.isEmpty {
                            StatusPill(text: model.t("agents.badge_official_auth", fallback: "Official · \(authMode)").replacingOccurrences(of: "{{mode}}", with: authMode), color: LapwingTheme.sky, dot: true)
                        } else {
                            Circle()
                                .fill(LapwingTheme.slate300Dark.opacity(0.65))
                                .frame(width: 6.5, height: 6.5)
                        }

                        if let sessions = agent.runningSessions, sessions > 0 {
                            StatusPill(text: "\(sessions)", color: LapwingTheme.emerald, dot: true, pulsing: true)
                        }
                    }

                    HStack(spacing: 6) {
                        if let path = agent.configPath, !path.isEmpty {
                            Text(LapwingTheme.shortenHomePath(path))
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                        Text("·")
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        Text(agentProtocolHint(agent.id))
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .lineLimit(1)
                    }
                }

                Spacer(minLength: 10)

                HStack(spacing: 8) {
                    // Gateway | Direct segmented toggle
                    modeSegmentedControl(agent: agent, chosenMode: chosenMode, connected: connected)

                    // Direct mode compatible provider picker
                    if chosenMode == .direct {
                        directProviderMenu(agent: agent, compatibleProviders: compatibleProviders, selected: chosenProvider)
                    }

                    // auto > model picker pill
                    Button {
                        pickerTarget = AgentPickerTarget(
                            id: agent.id,
                            title: model.t("agents.select_gateway_model_title", fallback: "Select Model for \(agent.name)").replacingOccurrences(of: "{{name}}", with: agent.name),
                            currentModel: chosenModel,
                            isCustomSetup: false
                        )
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: "sparkles")
                                .font(.system(size: 10.5))
                                .foregroundStyle(LapwingTheme.violetSoft)
                            Text(chosenModel)
                                .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                                .foregroundStyle(LapwingTheme.text900(scheme))
                                .lineLimit(1)
                                .frame(minWidth: 52, alignment: .leading)
                            Image(systemName: "chevron.right")
                                .font(.system(size: 9.5, weight: .semibold))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                    .buttonStyle(.plain)

                    // Conditional Switch button
                    if needsSwitch {
                        Button(chosenMode == .direct ? model.t("agents.btn_switch_to_direct", fallback: "Switch to Direct") : model.t("agents.btn_switch_to_gateway", fallback: "Switch to Gateway")) {
                            Task { await performApply(agent, mode: chosenMode, modelID: chosenModel) }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: chosenMode == .direct ? LapwingTheme.sky : LapwingTheme.violet500))
                        .disabled(busyAgent != nil)
                    }

                    // Toggle switch (ON applies, OFF opens Restore confirmation)
                    LapwingSwitch(
                        isOn: Binding(
                            get: { connected },
                            set: { on in
                                if on {
                                    Task { await performApply(agent, mode: chosenMode, modelID: chosenModel) }
                                } else {
                                    restoreTarget = agent
                                }
                            }
                        ),
                        activeColor: isDirectActive ? LapwingTheme.sky : LapwingTheme.emerald,
                        disabled: busyAgent == agent.id
                    )

                    if connected {
                        Button {
                            Task { await performTerminal(agent.id) }
                        } label: {
                            Image(systemName: "terminal")
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                                .frame(width: 28, height: 28)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        }
                        .buttonStyle(.plain)
                        .help(model.t("agents.btn_terminal", fallback: "Open Terminal"))

                        Button(model.t("agents.btn_test", fallback: "Test")) {
                            Task { await performTest(agent.id) }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .disabled(busyAgent != nil)
                    } else if agent.backupExists == true {
                        Button(model.t("agents.btn_restore_backup", fallback: "Restore Backup")) {
                            restoreTarget = agent
                        }
                        .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.amber))
                        .disabled(busyAgent != nil)
                    }

                    if isAgy {
                        Rectangle()
                            .fill(LapwingTheme.border(scheme))
                            .frame(width: 1, height: 20)
                            .padding(.horizontal, 2)

                        Button {
                            Task { await openAgyCredentials() }
                        } label: {
                            Image(systemName: "key")
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                                .frame(width: 30, height: 30)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        }
                        .buttonStyle(.plain)
                        .help(model.t("agents.btn_manage_agy_creds", fallback: "OAuth & Official Credentials"))
                    }
                }
            }
        }
    }

    private func modeSegmentedControl(agent: AgentInfo, chosenMode: AgentModeChoice, connected: Bool) -> some View {
        HStack(spacing: 1) {
            modeSegBtn(label: model.t("agents.mode_short_gateway", fallback: "Gateway"), active: chosenMode == .gateway, activeTint: connected ? LapwingTheme.violet500 : nil) {
                selectedModes[agent.id] = .gateway
            }
            modeSegBtn(label: model.t("agents.mode_short_direct", fallback: "Direct"), active: chosenMode == .direct, activeTint: connected ? LapwingTheme.sky : nil) {
                selectedModes[agent.id] = .direct
            }
        }
        .padding(2)
        .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(LapwingTheme.surface(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    private func modeSegBtn(label: String, active: Bool, activeTint: Color?, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(label)
                .font(.system(size: 11, weight: active ? .semibold : .medium))
                .foregroundStyle(
                    active
                        ? (activeTint.map { LapwingTheme.labelColor($0, scheme) } ?? LapwingTheme.text900(scheme))
                        : LapwingTheme.mutedText(scheme)
                )
                .padding(.horizontal, 9)
                .padding(.vertical, 4)
                .background(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .fill(active ? (activeTint.map { LapwingTheme.tint100($0, scheme) } ?? LapwingTheme.slate100(scheme)) : Color.clear)
                )
        }
        .buttonStyle(.plain)
    }

    // MARK: - Not Installed Section (2-col collapsible grid)

    private var notInstalledSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 8) {
                Button {
                    withAnimation(.easeInOut(duration: 0.16)) { expandNotInstalled.toggle() }
                } label: {
                    HStack(spacing: 7) {
                        Image(systemName: "arrow.down.to.line")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        Text(model.t("agents.section_uninstalled_title", fallback: "MORE AVAILABLE AGENTS (NOT INSTALLED)").uppercased())
                            .font(.system(size: 11.5, weight: .bold))
                            .tracking(0.4)
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        Text("\(notInstalledAgents.count)")
                            .font(.system(size: 10.5, weight: .bold))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 1.5)
                            .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                        Image(systemName: expandNotInstalled ? "chevron.down" : "chevron.right")
                            .font(.system(size: 9.5, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
                .buttonStyle(.plain)

                Spacer()

                Button {
                    Task {
                        await model.fetchAgents()
                        showToast(.success, "Re-detected local agents")
                    }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .frame(width: 28, height: 28)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
                .buttonStyle(.plain)
                .help(model.t("agents.btn_redetect_cli", fallback: "Re-detect agents"))
            }

            Text(model.t("agents.section_uninstalled_desc", fallback: "Not detected locally. Click Install to copy commands, then click Re-detect."))
                .font(.system(size: 11.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
                .padding(.top, -6)

            if expandNotInstalled {
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 10), GridItem(.flexible(), spacing: 10)], spacing: 10) {
                    ForEach(notInstalledAgents) { agent in
                        notInstalledCard(agent)
                    }
                }
            }
        }
    }

    private func notInstalledCard(_ agent: AgentInfo) -> some View {
        LapwingCard(padding: 13, cornerRadius: 14, fillColor: LapwingTheme.panel(scheme).opacity(0.75)) {
            HStack(spacing: 12) {
                ProviderGlyph(name: agent.name, type: agent.id, size: 34)
                    .opacity(0.55)
                VStack(alignment: .leading, spacing: 2) {
                    Text(agent.name)
                        .font(.system(size: 13, weight: .bold))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                    Text(shortAgentProtocol(agent.id))
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .lineLimit(1)
                }
                Spacer()

                HStack(spacing: 6) {
                    if let urlStr = agent.installURL ?? defaultInstallURL(agent.id), let url = URL(string: urlStr) {
                        Button {
                            NSWorkspace.shared.open(url)
                        } label: {
                            Image(systemName: "arrow.up.right.square")
                                .font(.system(size: 12))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .frame(width: 28, height: 28)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        }
                        .buttonStyle(.plain)
                        .help("Open docs")
                    }

                    let cmd = agent.installCommand ?? defaultInstallCmd(agent.id)
                    Menu {
                        Button(model.t("agents.tip_copy_install_cmd", fallback: "Copy install command")) {
                            model.copyToClipboard(cmd)
                            showToast(.success, model.t("agents.toast_install_cmd_copied", fallback: "Copied: \(cmd)"))
                        }
                        if let urlStr = agent.installURL ?? defaultInstallURL(agent.id), let url = URL(string: urlStr) {
                            Button(model.t("agents.btn_install_docs", fallback: "Open documentation")) { NSWorkspace.shared.open(url) }
                        }
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "square.and.arrow.down")
                                .font(.system(size: 11.5))
                            Image(systemName: "chevron.down")
                                .font(.system(size: 8.5, weight: .bold))
                        }
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .padding(.horizontal, 8)
                        .frame(height: 28)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                    .help(model.t("agents.btn_install", fallback: "Install command"))
                }
            }
        }
    }

    // MARK: - Custom AI Agent Setup Card

    private var customSetupCard: some View {
        LapwingCard(padding: 15, cornerRadius: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 12) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 11, style: .continuous)
                            .fill(LapwingTheme.tint100(LapwingTheme.violet500, scheme))
                        Image(systemName: "sparkles")
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(LapwingTheme.violetSoft)
                    }
                    .frame(width: 40, height: 40)

                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 8) {
                            Text(model.t("agents.custom_prompt_title", fallback: "Custom AI Agent Setup"))
                                .font(.system(size: 13.5, weight: .bold))
                                .foregroundStyle(LapwingTheme.text900(scheme))

                            if let pc = protocolCheck {
                                let ok = pc.ok == true
                                StatusPill(
                                    text: (ok ? model.t("agents.custom_prompt_status_ready", fallback: "Verified ({{passed}}/{{total}})") : model.t("agents.custom_prompt_status_partial", fallback: "Issues ({{passed}}/{{total}})"))
                                        .replacingOccurrences(of: "{{passed}}", with: "\(pc.passed ?? 0)")
                                        .replacingOccurrences(of: "{{total}}", with: "\(pc.total ?? 4)"),
                                    color: ok ? LapwingTheme.emerald : LapwingTheme.amber,
                                    dot: true
                                )
                            } else {
                                StatusPill(text: model.t("agents.custom_prompt_status_untested", fallback: "Unverified"), color: LapwingTheme.mutedText(scheme), dot: true)
                            }

                            StatusPill(text: model.t("agents.custom_prompt_badge", fallback: "Universal Prompt"), color: LapwingTheme.violet500)
                        }

                        HStack(spacing: 8) {
                            Text(gatewayBaseURL)
                                .font(.system(size: 11, weight: .medium, design: .monospaced))
                                .foregroundStyle(LapwingTheme.text700(scheme))
                                .padding(.horizontal, 7)
                                .padding(.vertical, 2)
                                .background(RoundedRectangle(cornerRadius: 6).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                                .textSelection(.enabled)

                            Text("OpenAI / Responses / Anthropic / Gemini")
                                .font(.system(size: 11))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                    }

                    Spacer()

                    HStack(spacing: 8) {
                        Button {
                            pickerTarget = AgentPickerTarget(
                                id: "__custom__",
                                title: "Select Model for Custom Setup",
                                currentModel: customModel,
                                isCustomSetup: true
                            )
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: "sparkles")
                                    .font(.system(size: 10.5))
                                    .foregroundStyle(LapwingTheme.violetSoft)
                                Text(customModel)
                                    .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 9.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .padding(.horizontal, 10)
                            .padding(.vertical, 6)
                            .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        }
                        .buttonStyle(.plain)

                        Button {
                            Task { await runProtocolCheck() }
                        } label: {
                            HStack(spacing: 5) {
                                Image(systemName: checkingProtocols ? "hourglass" : "waveform.path.ecg")
                                    .font(.system(size: 11.5))
                                Text(checkingProtocols ? model.t("agents.custom_prompt_checking", fallback: "Checking…") : model.t("agents.custom_prompt_check_btn", fallback: "Check"))
                            }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .disabled(checkingProtocols)

                        Button { showPromptDrawer = true } label: {
                            HStack(spacing: 5) {
                                Image(systemName: "eye")
                                    .font(.system(size: 11.5))
                                Text(model.t("agents.custom_prompt_preview", fallback: "Preview"))
                            }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())

                        Button {
                            Task { await copySetupPrompt() }
                        } label: {
                            HStack(spacing: 5) {
                                Image(systemName: "doc.on.doc")
                                    .font(.system(size: 11.5))
                                Text(model.t("agents.custom_prompt_copy", fallback: "Copy Setup Prompt"))
                            }
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .disabled(loadingGatewayKey)
                    }
                }

                // Live inline 4-protocol check strip
                if let results = protocolCheck?.results, !results.isEmpty {
                    Divider().background(LapwingTheme.borderSubtle(scheme))
                    HStack(spacing: 8) {
                        ForEach(results) { item in
                            let ok = item.ok == true
                            HStack(spacing: 6) {
                                Circle()
                                    .fill(ok ? LapwingTheme.emerald : LapwingTheme.rose)
                                    .frame(width: 6, height: 6)
                                Text(item.label ?? item.protocolName)
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                if let ms = item.latencyMS, ms > 0 {
                                    Text(LapwingTheme.formatLatency(ms))
                                        .font(.system(size: 10.5, design: .monospaced))
                                        .foregroundStyle(ok ? LapwingTheme.labelColor(LapwingTheme.emerald, scheme) : LapwingTheme.mutedText(scheme))
                                } else if let code = item.statusCode, code > 0 {
                                    Text("\(code)")
                                        .font(.system(size: 10.5, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                                }
                            }
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(ok ? LapwingTheme.emerald : LapwingTheme.rose, scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(ok ? LapwingTheme.emerald : LapwingTheme.rose, scheme), lineWidth: 0.75))
                            .help(item.error ?? (item.endpoint ?? ""))
                        }
                        Spacer()
                    }
                }
            }
        }
    }

    // MARK: - Help Modal

    private var helpModal: some View {
        CenteredModal(width: 560, onClose: { showHelpModal = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "questionmark.circle.fill")
                        .font(.system(size: 16))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("agents.mode_help_title", fallback: "Local Gateway vs Direct Mode"))
                            .font(.system(size: 14.5, weight: .bold))
                        Text(model.t("agents.how_to_use_subtitle", fallback: "How OpenLapwing patches CLI agent configurations safely"))
                            .font(.system(size: 11))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showHelpModal = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                VStack(alignment: .leading, spacing: 12) {
                    helpInfoBox(
                        title: model.t("agents.mode_help_gateway_title", fallback: "Local Gateway (Recommended)"),
                        color: LapwingTheme.violet500,
                        body: "Routes requests through http://127.0.0.1:\(gatewayPort) for cross-protocol translation (e.g. Claude Code / Codex / OpenCode → Gemini, Vertex AI, DeepSeek, or custom routes), automatic failover, and token analytics."
                    )
                    helpInfoBox(
                        title: model.t("agents.mode_help_direct_title", fallback: "Protocol Direct Mode"),
                        color: LapwingTheme.sky,
                        body: model.t("agents.mode_help_direct_desc", fallback: "Bypasses the local gateway when an upstream provider speaks the exact native wire protocol required by the agent. Ideal for minimal latency or standalone provider usage.")
                    )
                    helpInfoBox(
                        title: "Non-Destructive Backup & Restore",
                        color: LapwingTheme.emerald,
                        body: "Before the first write, OpenLapwing archives your untouched original config file (live-first-write) and patches only connection fields so plugins, hooks, MCP servers, and comments stay intact."
                    )
                }
                .padding(20)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Spacer()
                    Button(model.t("tour.got_it", fallback: "Got it")) { showHelpModal = false }
                        .buttonStyle(PrimaryVioletButtonStyle())
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func helpInfoBox(title: String, color: Color, body: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Circle().fill(color).frame(width: 7, height: 7)
                Text(title).font(.system(size: 12.5, weight: .bold))
            }
            Text(body)
                .font(.system(size: 11.5))
                .foregroundStyle(LapwingTheme.text700(scheme))
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.tint50(color, scheme)))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.tint200(color, scheme), lineWidth: 0.75))
    }

    // MARK: - agy Credentials Modal (3 radio cards + model chips)

    private var agyCredentialsModal: some View {
        let modelChips = ["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash", "claude-sonnet-4"]
        return CenteredModal(width: 540, onClose: { showAgyCredsModal = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "key.fill").font(.system(size: 15)).foregroundStyle(LapwingTheme.sky)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("agents.agy_modal_title", fallback: "Antigravity CLI (agy) Credentials"))
                            .font(.system(size: 14.5, weight: .bold))
                        Text(model.t("agents.section_config_only_desc", fallback: "Manage Google OAuth and official API credentials without manual JSON editing"))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showAgyCredsModal = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        agyRadioCard(
                            id: "oauth-personal",
                            title: model.t("agents.auth_mode_oauth", fallback: "Google OAuth (Recommended)"),
                            subtitle: model.t("agents.agy_source_oauth_desc", fallback: "Use your official signed-in Google account credentials."),
                            badge: agyInspection?.hasOAuthCreds == true ? "Detected" : nil
                        )
                        agyRadioCard(
                            id: "gemini-api-key",
                            title: model.t("agents.auth_mode_api_key", fallback: "Gemini API Key (AI Studio)"),
                            subtitle: model.t("agents.agy_source_manual_desc", fallback: "Official GEMINI_API_KEY written directly into agy settings."),
                            badge: agyInspection?.hasAPIKey == true ? (agyInspection?.maskedAPIKey ?? "Configured") : nil
                        )
                        agyRadioCard(
                            id: "vertex-ai",
                            title: model.t("agents.auth_mode_vertex", fallback: "Google Cloud Vertex AI"),
                            subtitle: "Authenticate via Application Default Credentials with Project ID & Region.",
                            badge: nil
                        )

                        if agyAuthMode == "gemini-api-key" {
                            VStack(alignment: .leading, spacing: 5) {
                                Text(model.t("agents.api_key_label", fallback: "Gemini API Key")).font(.system(size: 11.5, weight: .semibold))
                                SecureField("AIzaSy...", text: $agyAPIKey)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 12, design: .monospaced))
                                    .padding(9)
                                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            }
                        } else if agyAuthMode == "vertex-ai" {
                            HStack(spacing: 10) {
                                VStack(alignment: .leading, spacing: 5) {
                                    Text(model.t("agents.vertex_project_label", fallback: "GCP Project ID")).font(.system(size: 11.5, weight: .semibold))
                                    TextField("my-gcp-project", text: $agyProject)
                                        .textFieldStyle(.plain)
                                        .font(.system(size: 12, design: .monospaced))
                                        .padding(9)
                                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                }
                                VStack(alignment: .leading, spacing: 5) {
                                    Text(model.t("agents.vertex_region_label", fallback: "Region")).font(.system(size: 11.5, weight: .semibold))
                                    TextField("us-central1", text: $agyRegion)
                                        .textFieldStyle(.plain)
                                        .font(.system(size: 12, design: .monospaced))
                                        .padding(9)
                                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                }
                                .frame(width: 160)
                            }
                        }

                        VStack(alignment: .leading, spacing: 6) {
                            Text(model.t("agents.official_model_label", fallback: "Default Model")).font(.system(size: 11.5, weight: .semibold))
                            TextField("gemini-2.5-pro", text: $agyModel)
                                .textFieldStyle(.plain)
                                .font(.system(size: 12, design: .monospaced))
                                .padding(9)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            HStack(spacing: 6) {
                                ForEach(modelChips, id: \.self) { chip in
                                    Button(chip) { agyModel = chip }
                                        .buttonStyle(.plain)
                                        .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                                        .foregroundStyle(agyModel == chip ? .white : LapwingTheme.text700(scheme))
                                        .padding(.horizontal, 8)
                                        .padding(.vertical, 4)
                                        .background(Capsule().fill(agyModel == chip ? LapwingTheme.violet : LapwingTheme.slate100(scheme)))
                                }
                            }
                        }
                    }
                    .padding(20)
                }
                .frame(maxHeight: 420)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    if let path = agyInspection?.settingsPath ?? agyInspection?.configPath, !path.isEmpty {
                        Text(LapwingTheme.shortenHomePath(path))
                            .font(.system(size: 10.5, design: .monospaced))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .lineLimit(1)
                    }
                    Spacer()
                    Button(model.t("common.cancel", fallback: "Cancel")) { showAgyCredsModal = false }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Button(agySaving ? model.t("common.saving", fallback: "Saving…") : model.t("agents.save_creds_btn", fallback: "Save Credentials")) {
                        Task { await saveAgyCredentials() }
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(agySaving)
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func agyRadioCard(id: String, title: String, subtitle: String, badge: String?) -> some View {
        let selected = agyAuthMode == id
        return Button { agyAuthMode = id } label: {
            HStack(spacing: 12) {
                ZStack {
                    Circle()
                        .strokeBorder(selected ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1.5)
                        .frame(width: 16, height: 16)
                    if selected {
                        Circle().fill(LapwingTheme.violet).frame(width: 8, height: 8)
                    }
                }
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(title).font(.system(size: 12.5, weight: .bold)).foregroundStyle(LapwingTheme.text900(scheme))
                        if let badge {
                            StatusPill(text: badge, color: LapwingTheme.emerald)
                        }
                    }
                    Text(subtitle).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                }
                Spacer()
            }
            .padding(12)
            .background(RoundedRectangle(cornerRadius: 11).fill(selected ? LapwingTheme.tint50(LapwingTheme.violet500, scheme) : LapwingTheme.surface(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(selected ? LapwingTheme.tint200(LapwingTheme.violet500, scheme) : LapwingTheme.border(scheme), lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    // MARK: - Custom Prompt Preview Drawer

    private var customPromptDrawer: some View {
        let text = buildSetupPrompt()
        return SlideOverDrawer(width: 620, onClose: { showPromptDrawer = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "doc.text.magnifyingglass")
                        .font(.system(size: 16))
                        .foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("agents.custom_prompt_drawer_title", fallback: "Custom AI Agent Setup Prompt"))
                            .font(.system(size: 15, weight: .bold))
                        Text(model.t("agents.custom_prompt_drawer_subtitle", fallback: "Paste into any coding agent or AI assistant to auto-configure OpenLapwing"))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showPromptDrawer = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                HStack(spacing: 14) {
                    HStack(spacing: 2) {
                        ForEach(["EN", "ZH"], id: \.self) { lang in
                            Button(lang) { promptLang = lang }
                                .buttonStyle(.plain)
                                .font(.system(size: 11, weight: .bold))
                                .foregroundStyle(promptLang == lang ? .white : LapwingTheme.text700(scheme))
                                .padding(.horizontal, 12)
                                .padding(.vertical, 5)
                                .background(RoundedRectangle(cornerRadius: 7).fill(promptLang == lang ? LapwingTheme.violet : Color.clear))
                        }
                    }
                    .padding(2)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    HStack(spacing: 8) {
                        LapwingSwitch(isOn: $promptIncludeKey, activeColor: LapwingTheme.violet)
                        Text(model.t("agents.custom_prompt_toggle_include_key", fallback: "Include API Key"))
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        if loadingGatewayKey {
                            ProgressView()
                                .controlSize(.small)
                        } else if promptIncludeKey && gatewayHasAPIKey && (plainGatewayKey.isEmpty || plainGatewayKey.contains("•")) {
                            Button("Retry") {
                                Task { _ = await fetchPlainGatewayKey() }
                            }
                            .buttonStyle(.plain)
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(LapwingTheme.amber)
                        }
                    }
                    Spacer()
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    Text(text)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(16)
                        .background(RoundedRectangle(cornerRadius: 12).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        .padding(20)
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Button(model.t("common.close", fallback: "Close")) { showPromptDrawer = false }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Spacer()
                    Button {
                        Task { await copySetupPrompt() }
                    } label: {
                        Label(model.t("agents.custom_prompt_copy", fallback: "Copy Setup Prompt"), systemImage: "doc.on.doc")
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                    .disabled(loadingGatewayKey)
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    // MARK: - Helpers & Actions

    private func isAgentConnected(_ agent: AgentInfo) -> Bool {
        agent.activeMode == "gateway" || agent.activeMode == "direct_provider" || agent.status == "configured"
    }

    private func syncLocalAgentDefaults() {
        for agent in model.agents {
            if selectedModes[agent.id] == nil {
                selectedModes[agent.id] = agent.activeMode == "direct_provider" ? .direct : .gateway
            }
            if selectedModels[agent.id] == nil {
                selectedModels[agent.id] = (agent.activeModel?.isEmpty == false ? agent.activeModel! : "auto")
            }
            let compatible = compatibleDirectProviders(for: agent.id)
            if let existing = selectedProviders[agent.id], compatible.contains(where: { $0.name == existing }) {
                continue
            }
            if let active = agent.activeProvider, compatible.contains(where: { $0.name == active }) {
                selectedProviders[agent.id] = active
            } else {
                selectedProviders[agent.id] = compatible.first?.name
            }
        }
    }

    private func directProviderMenu(agent: AgentInfo, compatibleProviders: [ProviderRecord], selected: String) -> some View {
        Group {
            if compatibleProviders.isEmpty {
                HStack(spacing: 5) {
                    Image(systemName: "exclamationmark.triangle")
                        .font(.system(size: 10))
                        .foregroundStyle(LapwingTheme.amber)
                    Text(model.t("agents.no_compatible_provider", fallback: "No compatible provider"))
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                        .lineLimit(1)
                }
                .padding(.horizontal, 9)
                .padding(.vertical, 6)
                .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(LapwingTheme.tint50(LapwingTheme.amber, scheme)))
                .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 1))
                .help("Configure a provider matching \(agentProtocolHint(agent.id)) to use Direct Mode.")
            } else {
                Menu {
                    ForEach(compatibleProviders, id: \.name) { prov in
                        Button {
                            selectedProviders[agent.id] = prov.name
                        } label: {
                            HStack {
                                Text(prov.label?.isEmpty == false ? "\(prov.label!) (\(prov.name))" : prov.name)
                                if prov.name == selected {
                                    Image(systemName: "checkmark")
                                }
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "server.rack")
                            .font(.system(size: 10))
                            .foregroundStyle(LapwingTheme.sky)
                        Text(selected.isEmpty ? compatibleProviders[0].name : selected)
                            .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                            .lineLimit(1)
                        Image(systemName: "chevron.down")
                            .font(.system(size: 8.5, weight: .bold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 6)
                    .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }
                .menuStyle(.borderlessButton)
                .fixedSize()
                .help("Select compatible upstream provider for Direct Mode")
            }
        }
    }

    private func isVertexProvider(_ p: ProviderRecord) -> Bool {
        let t = (p.type ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return t == "gcp_vertex_ai" || t == "vertex_ai" || t == "gcp"
    }

    private func isAIStudioProvider(_ p: ProviderRecord) -> Bool {
        let t = (p.type ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return t == "google_ai_studio" || t == "ai_studio"
    }

    private func isOpenAIResponsesProvider(_ p: ProviderRecord) -> Bool {
        let t = (p.type ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return t == "openai_responses" || t == "responses"
    }

    private func isOpenAIChatCompatibleProvider(_ p: ProviderRecord) -> Bool {
        let t = (p.type ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return t == "openai_chat" || t == "openai_compatible" || t == "openrouter" || t == "nvidia"
    }

    private func isAnthropicProvider(_ p: ProviderRecord) -> Bool {
        let t = (p.type ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return t == "anthropic" || t == "anthropic_messages" || t == "anthropic_compatible"
    }

    private func isLocalNoAuthURL(_ raw: String?) -> Bool {
        let s = (raw ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty else { return false }
        let normalized = s.contains("://") ? s : "http://\(s)"
        guard let host = URL(string: normalized)?.host?.lowercased() else { return false }
        return host == "localhost" || host == "127.0.0.1" || host == "0.0.0.0" || host == "::1" || host == "[::1]" || host == "host.docker.internal" || host.hasSuffix(".local")
    }

    private func isProviderEnabledWithCredentials(_ p: ProviderRecord, activeProviders: [String]?) -> Bool {
        let nameLower = p.name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let active = activeProviders, !active.contains(where: { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == nameLower }) {
            return false
        }
        let hasKey = !(p.apiKey ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let hasCreds = !(p.credentialsJSON ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        if isVertexProvider(p) || nameLower == "gcp" || nameLower.hasPrefix("gcp-") {
            let authType = (p.authType ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let useCreds = authType == "credentials_json" || (authType.isEmpty && hasCreds && !hasKey)
            return useCreds ? hasCreds : hasKey
        }
        if hasKey || hasCreds { return true }
        if isAIStudioProvider(p) { return false }
        return isLocalNoAuthURL(p.baseURL)
    }

    private func compatibleDirectProviders(for agentID: String) -> [ProviderRecord] {
        let all = model.config?.config.providers ?? []
        let activeList = model.config?.config.activeProviders
        let enabled = all.filter { isProviderEnabledWithCredentials($0, activeProviders: activeList) }
        switch agentID.lowercased() {
        case "codex":
            return enabled.filter(isOpenAIResponsesProvider)
        case "claude", "claude-code":
            return enabled.filter(isAnthropicProvider)
        case "opencode":
            return enabled.filter(isOpenAIChatCompatibleProvider)
        case "openclaw", "hermes":
            return enabled.filter { isOpenAIChatCompatibleProvider($0) || isAnthropicProvider($0) }
        case "pi":
            return enabled.filter { isOpenAIChatCompatibleProvider($0) || isOpenAIResponsesProvider($0) || isAnthropicProvider($0) }
        case "agy", "antigravity":
            return enabled.filter { isVertexProvider($0) || isAIStudioProvider($0) }
        default:
            return []
        }
    }

    private func agentProtocolHint(_ id: String) -> String {
        switch id.lowercased() {
        case "claude", "claude-code": return "Anthropic Messages (/v1/messages)"
        case "opencode": return "OpenAI Compatible (/v1/chat/completions)"
        case "agy", "antigravity": return "Gemini / Vertex AI (/v1beta/models)"
        case "codex": return "OpenAI Responses (/v1/responses)"
        case "openclaw", "hermes": return "OpenAI / Anthropic"
        case "pi": return "OpenAI / Responses / Anthropic"
        default: return "Multi-protocol"
        }
    }

    private func shortAgentProtocol(_ id: String) -> String {
        switch id.lowercased() {
        case "codex": return "OpenAI Responses (/v1/responses)"
        case "openclaw", "hermes": return "OpenAI / Anthropic"
        case "pi": return "OpenAI / Responses / Anthropic"
        case "claude", "claude-code": return "Anthropic Messages (/v1/messages)"
        case "opencode": return "OpenAI Compatible (/v1/chat/completions)"
        case "agy", "antigravity": return "Gemini / Vertex AI (/v1beta/models)"
        default: return "Multi-protocol"
        }
    }

    private func defaultInstallURL(_ id: String) -> String? {
        switch id.lowercased() {
        case "codex": return "https://github.com/openai/codex"
        case "claude", "claude-code": return "https://docs.anthropic.com/en/docs/claude-code"
        case "opencode": return "https://opencode.ai/docs"
        case "openclaw": return "https://openclaw.ai"
        case "hermes": return "https://github.com/NousResearch/hermes-agent"
        case "pi": return "https://github.com/badlogic/pi-mono"
        default: return nil
        }
    }

    private func defaultInstallCmd(_ id: String) -> String {
        switch id.lowercased() {
        case "codex": return "npm i -g @openai/codex"
        case "claude", "claude-code": return "npm i -g @anthropic-ai/claude-code"
        case "opencode": return "curl -fsSL https://opencode.ai/install | bash"
        case "openclaw": return "npm i -g openclaw"
        case "hermes": return "pipx install hermes-agent"
        case "pi": return "npm i -g @mariozechner/pi-coding-agent"
        default: return "npm i -g \(id)"
        }
    }

    private func fetchPlainGatewayKey() async -> String {
        let cached = plainGatewayKey.trimmingCharacters(in: .whitespacesAndNewlines)
        if !cached.isEmpty && !cached.contains("•") {
            return cached
        }
        guard gatewayHasAPIKey else { return "" }
        loadingGatewayKey = true
        defer { loadingGatewayKey = false }
        do {
            let secret = try await model.admin.revealProviderSecret("__gateway__")
            let trimmed = secret.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty && !trimmed.contains("•") {
                plainGatewayKey = trimmed
                return trimmed
            }
        } catch {
            // Fall through to empty string; caller will show placeholder/warning instead of masked value.
        }
        return ""
    }

    private func buildSetupPrompt(resolvedKey: String? = nil) -> String {
        let keyLine: String
        if promptIncludeKey {
            let candidate = (resolvedKey ?? plainGatewayKey).trimmingCharacters(in: .whitespacesAndNewlines)
            if !candidate.isEmpty && !candidate.contains("•") {
                keyLine = candidate
            } else if gatewayHasAPIKey {
                keyLine = "<YOUR_LAPWING_API_KEY>"
            } else {
                keyLine = "not-required"
            }
        } else if gatewayHasAPIKey {
            keyLine = "<YOUR_LAPWING_API_KEY>"
        } else {
            keyLine = "not-required"
        }

        if promptLang == "ZH" {
            return """
            请将当前 AI 编程助手 / 客户端连接到我的本地 OpenLapwing 多协议网关：

            - Base URL: \(gatewayBaseURL)
            - 默认模型: \(customModel)
            - API Key: \(keyLine)

            支持协议端点：
            1. OpenAI Chat Completions: \(gatewayBaseURL)/v1/chat/completions
            2. OpenAI Responses API:    \(gatewayBaseURL)/v1/responses
            3. Anthropic Messages API:  \(gatewayBaseURL)/v1/messages
            4. Gemini Native API:       \(gatewayBaseURL)/v1beta/models/\(customModel):generateContent

            请仅修改连接相关字段，保留我原有的插件、Hooks 与 MCP 配置，并在修改前做好备份。
            """
        }

        return """
        Please configure this AI coding agent / client to connect to my local OpenLapwing multi-protocol gateway:

        - Base URL: \(gatewayBaseURL)
        - Default Model: \(customModel)
        - API Key: \(keyLine)

        Supported protocol endpoints:
        1. OpenAI Chat Completions: \(gatewayBaseURL)/v1/chat/completions
        2. OpenAI Responses API:    \(gatewayBaseURL)/v1/responses
        3. Anthropic Messages API:  \(gatewayBaseURL)/v1/messages
        4. Gemini Native API:       \(gatewayBaseURL)/v1beta/models/\(customModel):generateContent

        Back up the existing config file first and only patch connection-related fields, preserving all plugins, hooks, and MCP entries.
        """
    }

    private func copySetupPrompt() async {
        var resolved: String?
        if promptIncludeKey && gatewayHasAPIKey {
            let key = await fetchPlainGatewayKey()
            if key.isEmpty || key.contains("•") {
                showToast(.info, model.t("agents.custom_prompt_key_unavailable", fallback: "Could not reveal plaintext API key; copied with placeholder instead."))
            } else {
                resolved = key
            }
        }
        let text = buildSetupPrompt(resolvedKey: resolved)
        model.copyToClipboard(text)
        showToast(.success, model.t("agents.custom_prompt_copied_toast", fallback: "Copied setup prompt"))
    }

    private func performApply(_ agent: AgentInfo, mode: AgentModeChoice, modelID: String) async {
        busyAgent = agent.id
        defer { busyAgent = nil }
        do {
            if mode == .direct {
                let compatible = compatibleDirectProviders(for: agent.id)
                let chosen: String?
                if let sel = selectedProviders[agent.id], compatible.contains(where: { $0.name == sel }) {
                    chosen = sel
                } else {
                    chosen = compatible.first?.name
                }
                guard let provider = chosen else {
                    showToast(.error, "No compatible Direct Mode provider configured for \(agent.name) (\(agentProtocolHint(agent.id))). Use Local Gateway instead.")
                    return
                }
                selectedProviders[agent.id] = provider
                let res = try await model.admin.applyAgentProvider(agentID: agent.id, provider: provider, model: modelID)
                showToast(.success, res.message ?? "Connected \(agent.name) in Direct Mode (\(provider))")
            } else {
                let res = try await model.admin.applyAgent(agentID: agent.id, model: modelID)
                showToast(.success, res.message ?? "Connected \(agent.name) via Local Gateway")
            }
            await model.fetchAgents()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func performRestore(_ id: String) async {
        busyAgent = id
        defer { busyAgent = nil }
        do {
            let res = try await model.admin.restoreAgent(agentID: id)
            showToast(.success, res.message ?? model.t("agents.toast_restored", fallback: "Restored original configuration").replacingOccurrences(of: "{{name}}", with: id))
            await model.fetchAgents()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func performTest(_ id: String) async {
        busyAgent = id
        defer { busyAgent = nil }
        do {
            let res = try await model.admin.testAgent(agentID: id)
            showToast(.success, res.message ?? model.t("agents.test_success", fallback: "Agent check passed"))
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func performTerminal(_ id: String) async {
        do {
            _ = try await model.admin.launchAgentTerminal(agentID: id)
            showToast(.success, model.t("agents.terminal_launched", fallback: "Launched terminal"))
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func runProtocolCheck() async {
        checkingProtocols = true
        defer { checkingProtocols = false }
        do {
            let res = try await model.admin.protocolCheck(model: customModel)
            protocolCheck = res
            showToast(res.ok == true ? .success : .info, "Protocol check: \(res.passed ?? 0)/\(res.total ?? 4) passed")
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func openAgyCredentials() async {
        showAgyCredsModal = true
        do {
            var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/api/agents/config-only"))
            var comps = URLComponents(url: model.admin.baseURL.appendingPathComponent("/api/agents/config-only"), resolvingAgainstBaseURL: false)
            comps?.queryItems = [URLQueryItem(name: "agent", value: "agy")]
            req.url = comps?.url
            if let tok = model.admin.readAdminToken() {
                req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token")
            }
            let (data, _) = try await URLSession.shared.data(for: req)
            if let decoded = try? JSONDecoder().decode(AgyConfigInspection.self, from: data) {
                agyInspection = decoded
                if let m = decoded.authMode, !m.isEmpty {
                    switch m {
                    case "oauth-personal", "gemini-api-key", "vertex-ai":
                        agyAuthMode = m
                    default:
                        agyAuthMode = "oauth-personal"
                    }
                }
                if let mdl = decoded.model, !mdl.isEmpty { agyModel = mdl }
                if let p = decoded.vertexProject ?? decoded.googleProject { agyProject = p }
                if let r = decoded.vertexRegion ?? decoded.googleRegion, !r.isEmpty { agyRegion = r }
            }
        } catch {
            // Leave modal editable
        }
    }

    private func saveAgyCredentials() async {
        agySaving = true
        defer { agySaving = false }
        var payload: [String: Any] = [
            "agent": "agy",
            "auth_mode": agyAuthMode,
            "model": agyModel
        ]
        if agyAuthMode == "gemini-api-key" && !agyAPIKey.isEmpty {
            payload["api_key"] = agyAPIKey
        } else if agyAuthMode == "vertex-ai" {
            payload["vertex_project"] = agyProject
            payload["vertex_region"] = agyRegion
        }
        do {
            var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/api/agents/config-only"))
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            if let tok = model.admin.readAdminToken() {
                req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token")
            }
            req.httpBody = try JSONSerialization.data(withJSONObject: payload)
            let (data, resp) = try await URLSession.shared.data(for: req)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                let msg = String(data: data, encoding: .utf8) ?? "Failed to save credentials"
                showToast(.error, msg)
                return
            }
            showAgyCredsModal = false
            agyAPIKey = ""
            showToast(.success, model.t("agents.save_creds_success", fallback: "Saved Antigravity CLI credentials"))
            await model.fetchAgents()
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
