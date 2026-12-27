import AppKit
import Foundation
import LapwingClient
import ServiceManagement
import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private enum SettingsSection: String, CaseIterable, Identifiable {
        case general, network, backup, about
        var id: String { rawValue }
        var title: String {
            switch self {
            case .general: return "General"
            case .network: return "Network & Security"
            case .backup: return "Data & Backup"
            case .about: return "About"
            }
        }
        var symbol: String {
            switch self {
            case .general: return "slider.horizontal.3"
            case .network: return "network"
            case .backup: return "externaldrive"
            case .about: return "info.circle"
            }
        }
    }

    @State private var section: SettingsSection = .general

    // Form fields
    @State private var port = "8399"
    @State private var proxyURL = ""
    @State private var apiKey = ""
    @State private var showAPIKey = false
    @State private var allowLan = false
    @State private var logRetentionDays = 365
    @State private var launchAtLogin = false
    @State private var minimizeToTray = true
    @State private var verboseLogging = false
    @State private var saving = false
    @State private var isDirty = false
    @State private var suppressDirtyTracking = false

    // Proxy test
    @State private var testingProxy = false
    @State private var proxyTestBanner: (ok: Bool, text: String)?

    // Backup
    @State private var includeSecrets = true
    @State private var exportPassphrase = ""
    @State private var showExportPass = false
    @State private var exportBusy = false
    @State private var importContent = ""
    @State private var importFileName = ""
    @State private var importPassphrase = ""
    @State private var importMode = "merge"
    @State private var backupPreview: BackupPreview?
    @State private var importBusy = false
    @State private var showClearLogsConfirm = false
    @State private var showReplaceConfirm = false

    // About
    @State private var goRuntime = ""
    @State private var starDismissed = UserDefaults.standard.bool(forKey: "LAPWING_STAR_DISMISSED")
    @State private var toast: (kind: ToastPillView.Kind, text: String)?

    private static let supportedLocales = ["en", "zh", "zh-TW", "ru", "fr", "pt", "es", "ja", "tr", "de", "nl", "id", "fi"]

    private var versionLabel: String {
        let v = model.health?.version ?? model.config?.version ?? "0.1.18"
        return v.hasPrefix("v") ? v : "v\(v)"
    }

    private var gatewayBaseURL: String {
        "http://127.0.0.1:\(port.isEmpty ? "8399" : port)"
    }

    var body: some View {
        ZStack {
            VStack(alignment: .leading, spacing: 18) {
                headerRow

                HStack(alignment: .top, spacing: 20) {
                    subNavSidebar
                    ScrollView {
                        VStack(alignment: .leading, spacing: 16) {
                            switch section {
                            case .general: generalPane
                            case .network: networkPane
                            case .backup: backupPane
                            case .about: aboutPane
                            }
                        }
                        .padding(20)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                }
                .frame(maxHeight: .infinity)
            }
            .padding(24)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            if showClearLogsConfirm {
                CenteredModal(width: 440, onClose: { showClearLogsConfirm = false }) {
                    ConfirmDialogView(
                        title: model.t("settings.confirm_clear_logs_title", fallback: "Clear All Request Logs"),
                        subtitle: model.config?.config.dbPath,
                        description: model.t("settings.confirm_clear_logs", fallback: "Permanently delete all recorded request logs, latency metrics, and token history from SQLite? Provider keys and routing rules will not be affected."),
                        icon: "trash.fill",
                        confirmLabel: model.t("settings.btn_clear_logs", fallback: "Clear Logs"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .danger,
                        onConfirm: {
                            showClearLogsConfirm = false
                            Task {
                                await model.clearLogs()
                                showToast(.success, model.t("settings.clear_logs_success", fallback: "Cleared all request logs"))
                            }
                        },
                        onCancel: { showClearLogsConfirm = false }
                    )
                }
            }

            if showReplaceConfirm {
                CenteredModal(width: 440, onClose: { showReplaceConfirm = false }) {
                    ConfirmDialogView(
                        title: model.t("settings.backup_confirm_replace_title", fallback: "Replace Existing Configuration?"),
                        description: model.t("settings.backup_confirm_replace_desc", fallback: "Replace mode overwrites existing providers and route chains with the contents of this backup. Make sure you have exported a backup of your current setup first.").replacingOccurrences(of: "{{count}}", with: "\(backupPreview?.providerCount ?? 0)"),
                        icon: "exclamationmark.triangle.fill",
                        confirmLabel: model.t("settings.backup_confirm_replace_btn", fallback: "Confirm & Replace"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .warning,
                        onConfirm: {
                            showReplaceConfirm = false
                            Task { await performImport() }
                        },
                        onCancel: { showReplaceConfirm = false }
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
            loadFromConfig()
            consumePendingSection()
            Task { await fetchRuntimeInfo() }
        }
        .onChange(of: model.pendingSettingsSection) { _, _ in
            consumePendingSection()
        }
        .onChange(of: model.config?.config) { _, _ in
            if !isDirty { loadFromConfig() }
        }
    }

    // MARK: - Header

    private var headerRow: some View {
        HStack(alignment: .top) {
            VStack(alignment: .leading, spacing: 4) {
                Text(model.t("settings.title", fallback: "Settings"))
                    .font(.system(size: 26, weight: .bold))
                    .foregroundStyle(LapwingTheme.text900(scheme))
                Text(model.t("settings.subtitle", fallback: "Gateway runtime, network, authentication, and fallback policies"))
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            Spacer()
            HStack(spacing: 10) {
                if isDirty {
                    StatusPill(text: model.t("settings.unsaved_changes", fallback: "Unsaved changes"), color: LapwingTheme.amber, dot: true)
                }
                Button {
                    Task { await saveSettings() }
                } label: {
                    Label(saving ? model.t("common.saving", fallback: "Saving…") : model.t("settings.save_settings", fallback: "Save Settings"), systemImage: "square.and.arrow.down")
                }
                .buttonStyle(PrimaryVioletButtonStyle())
                .keyboardShortcut("s", modifiers: .command)
                .disabled(saving)
            }
        }
    }

    // MARK: - Left Sub-Nav (4 items)

    private var subNavSidebar: some View {
        VStack(spacing: 4) {
            ForEach(SettingsSection.allCases) { item in
                let active = section == item
                Button { section = item } label: {
                    HStack(spacing: 9) {
                        Image(systemName: item.symbol)
                            .font(.system(size: 13))
                            .frame(width: 17)
                        Text(localizedSectionTitle(item))
                            .font(.system(size: 12.5, weight: active ? .semibold : .medium))
                        Spacer()
                        if item == .about {
                            Text(versionLabel)
                                .font(.system(size: 10.5, design: .monospaced))
                                .foregroundStyle(active ? LapwingTheme.activeNavFG(scheme) : LapwingTheme.mutedText(scheme))
                        }
                    }
                    .foregroundStyle(active ? LapwingTheme.activeNavFG(scheme) : LapwingTheme.text700(scheme))
                    .padding(.horizontal, 12)
                    .padding(.vertical, 9)
                    .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(active ? LapwingTheme.activeNavBG(scheme) : Color.clear))
                }
                .buttonStyle(.plain)
            }
            Spacer()
        }
        .frame(width: 220)
    }

    // MARK: - 10a General

    private var generalPane: some View {
        VStack(alignment: .leading, spacing: 14) {
            sectionHeader(model.t("settings.sec_general", fallback: "General"), hint: model.t("settings.general_instant_effect_tip", fallback: "General preferences take effect immediately"))
            Divider().background(LapwingTheme.borderSubtle(scheme))

            VStack(spacing: 0) {
                HStack {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 7) {
                            Image(systemName: "globe")
                                .font(.system(size: 13))
                                .foregroundStyle(LapwingTheme.violetSoft)
                            Text(model.t("settings.lbl_language", fallback: "Display Language")).font(.system(size: 13, weight: .bold))
                        }
                        Text(model.t("settings.language_desc", fallback: "Choose the interface display language"))
                            .font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Picker("", selection: Binding(
                        get: { model.localeCode },
                        set: { code in
                            model.setAndPersistLocale(code)
                            showToast(.success, "Language switched to \(LapwingTheme.languageTitle(code))")
                        }
                    )) {
                        ForEach(Self.supportedLocales, id: \.self) { code in
                            Text(LapwingTheme.languageTitle(code)).tag(code)
                        }
                    }
                    .pickerStyle(.menu)
                    .frame(width: 170)
                }
                .padding(16)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                toggleRow(
                    title: model.t("settings.lbl_autostart", fallback: "Launch at Login"),
                    subtitle: model.t("settings.autostart_desc", fallback: "Automatically start OpenLapwing in background when you log in"),
                    isOn: Binding(
                        get: { launchAtLogin },
                        set: { val in
                            launchAtLogin = val
                            applyLaunchAtLogin(val)
                            Task { await saveInstantPrefs() }
                        }
                    )
                )

                Divider().background(LapwingTheme.borderSubtle(scheme))

                toggleRow(
                    title: model.t("settings.lbl_minimize_tray", fallback: "Minimize to Tray on Close"),
                    subtitle: model.t("settings.minimize_tray_desc", fallback: "Keep gateway running in background menu bar when main window is closed"),
                    isOn: Binding(
                        get: { minimizeToTray },
                        set: { val in
                            minimizeToTray = val
                            Task { await saveInstantPrefs() }
                        }
                    )
                )

                Divider().background(LapwingTheme.borderSubtle(scheme))

                toggleRow(
                    title: model.t("settings.lbl_verbose_log", fallback: "Verbose Debug Logging"),
                    subtitle: model.t("settings.verbose_log_desc", fallback: "Output full request context and routing logs in terminal"),
                    isOn: Binding(
                        get: { verboseLogging },
                        set: { val in
                            verboseLogging = val
                            Task { await saveInstantPrefs() }
                        }
                    )
                )
            }
            .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.45)))
            .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
        }
    }

    private func toggleRow(title: String, subtitle: String, isOn: Binding<Bool>) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.system(size: 13, weight: .bold))
                Text(subtitle).font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            Spacer()
            LapwingSwitch(isOn: isOn, activeColor: LapwingTheme.violet)
        }
        .padding(16)
    }

    // MARK: - 10b Network & Security

    private var networkPane: some View {
        VStack(alignment: .leading, spacing: 14) {
            sectionHeader(model.t("settings.sec_network", fallback: "Network & Security"), hint: model.t("settings.auto_save_tip", fallback: "Click 'Save Settings' in top right after making changes"))
            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Gateway Listener
            innerCard {
                HStack(spacing: 7) {
                    Image(systemName: "server.rack").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.violetSoft)
                    Text(model.t("settings.network_gateway_title", fallback: "Gateway Listener")).font(.system(size: 13, weight: .bold))
                }
                HStack(alignment: .top, spacing: 14) {
                    VStack(alignment: .leading, spacing: 5) {
                        Text(model.t("settings.lbl_port", fallback: "Gateway Port")).font(.system(size: 11.5, weight: .semibold))
                        TextField("8399", text: $port)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12.5, design: .monospaced))
                            .padding(.horizontal, 11).padding(.vertical, 8)
                            .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                            .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            .onChange(of: port) { _, _ in isDirty = true }
                        Text(model.t("settings.port_hint", fallback: "Local AI gateway listening port, defaults to 8399"))
                            .font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    VStack(alignment: .leading, spacing: 5) {
                        Text(model.t("settings.lbl_gateway_url", fallback: "Gateway Base URL")).font(.system(size: 11.5, weight: .semibold))
                        HStack {
                            Text(gatewayBaseURL)
                                .font(.system(size: 12.5, design: .monospaced))
                                .textSelection(.enabled)
                            Spacer()
                            Button {
                                model.copyToClipboard(gatewayBaseURL)
                                showToast(.success, model.t("settings.toast_url_copied", fallback: "Copied base URL"))
                            } label: {
                                Image(systemName: "doc.on.doc").font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .buttonStyle(.plain)
                        }
                        .padding(.horizontal, 11).padding(.vertical, 8)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme).opacity(0.65)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        Text(model.t("settings.url_hint", fallback: "Base entry URL for local clients connecting to this gateway"))
                            .font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
            }

            // Upstream HTTP / SOCKS5 Proxy URL
            innerCard {
                Text(model.t("settings.lbl_proxy_url", fallback: "Upstream HTTP / SOCKS5 Proxy URL")).font(.system(size: 13, weight: .bold))
                HStack(spacing: 8) {
                    TextField(model.t("settings.proxy_placeholder", fallback: "http://127.0.0.1:7890 or socks5://127.0.0.1:7890"), text: $proxyURL)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12, design: .monospaced))
                        .padding(.horizontal, 11).padding(.vertical, 8)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                        .onChange(of: proxyURL) { _, _ in isDirty = true }

                    Button {
                        Task { await testProxy() }
                    } label: {
                        Label(testingProxy ? model.t("common.testing", fallback: "Testing…") : model.t("settings.btn_test_proxy", fallback: "Test Proxy"), systemImage: "arrow.triangle.2.circlepath")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(testingProxy)
                }

                Text(model.t("settings.proxy_desc", fallback: "Local proxy through which the gateway calls upstream APIs. Leave empty to automatically follow system & environment proxy settings (direct if none)."))
                    .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))

                Text("\(model.t("settings.quick_fill", fallback: "Quick presets")):").font(.system(size: 10.5, weight: .medium)).foregroundStyle(LapwingTheme.mutedText(scheme))
                HStack(spacing: 6) {
                    presetChip("Clash / Mihomo (7890)", "http://127.0.0.1:7890")
                    presetChip("v2ray / Xray (10808)", "http://127.0.0.1:10808")
                    presetChip("Shadowsocks (1080)", "socks5://127.0.0.1:1080")
                }
                presetChip(model.t("settings.clear_direct", fallback: "Clear (Auto / System)"), "", highlightEmpty: true)

                if let banner = proxyTestBanner {
                    HStack(spacing: 7) {
                        Image(systemName: banner.ok ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                            .foregroundStyle(banner.ok ? LapwingTheme.emerald : LapwingTheme.rose)
                        Text(banner.text).font(.system(size: 11.5)).foregroundStyle(LapwingTheme.text900(scheme))
                        Spacer()
                    }
                    .padding(9)
                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint50(banner.ok ? LapwingTheme.emerald : LapwingTheme.rose, scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(banner.ok ? LapwingTheme.emerald : LapwingTheme.rose, scheme), lineWidth: 0.75))
                }
            }

            // Gateway API Key (Master Key)
            innerCard {
                HStack {
                    HStack(spacing: 7) {
                        Image(systemName: "key").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.violetSoft)
                        Text(model.t("settings.lbl_api_key", fallback: "Gateway API Key (Master Key)")).font(.system(size: 13, weight: .bold))
                    }
                    Spacer()
                    Button {
                        apiKey = generateStrongKey()
                        isDirty = true
                        showToast(.info, model.t("settings.generated_key_hint", fallback: "Generated strong gateway key. Click Save Settings to apply!"))
                    } label: {
                        Label(model.t("settings.btn_generate_key", fallback: "Generate Strong Key"), systemImage: "sparkles")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.violetSoft)
                    }
                    .buttonStyle(.plain)
                }

                HStack(spacing: 8) {
                    Group {
                        if showAPIKey {
                            TextField(model.t("settings.api_key_placeholder", fallback: "Leave empty for no-auth dev mode (recommended for local use)"), text: $apiKey)
                        } else {
                            SecureField(model.t("settings.api_key_placeholder", fallback: "Leave empty for no-auth dev mode (recommended for local use)"), text: $apiKey)
                        }
                    }
                    .textFieldStyle(.plain)
                    .font(.system(size: 12, design: .monospaced))
                    .onChange(of: apiKey) { _, _ in
                        if !suppressDirtyTracking { isDirty = true }
                    }

                    if !apiKey.isEmpty {
                        Button {
                            Task {
                                var val = apiKey
                                if val.contains("•") {
                                    guard let plain = await resolvePlainGatewayKey() else {
                                        showToast(.error, model.t("settings.reveal_key_failed", fallback: "Failed to reveal gateway API key"))
                                        return
                                    }
                                    val = plain
                                }
                                model.copyToClipboard(val)
                                showToast(.success, model.t("common.copied", fallback: "Copied API key"))
                            }
                        } label: { Image(systemName: "doc.on.doc").foregroundStyle(LapwingTheme.mutedText(scheme)) }
                        .buttonStyle(.plain)
                    }
                    Button {
                        Task {
                            if !showAPIKey && apiKey.contains("•") {
                                guard await resolvePlainGatewayKey() != nil else {
                                    showToast(.error, model.t("settings.reveal_key_failed", fallback: "Failed to reveal gateway API key"))
                                    return
                                }
                            }
                            showAPIKey.toggle()
                        }
                    } label: {
                        Image(systemName: showAPIKey ? "eye.slash" : "eye").foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 11).padding(.vertical, 8)
                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                VStack(alignment: .leading, spacing: 3) {
                    Text("\(model.t("settings.key_instructions_title", fallback: "Authentication Rules & Client Usage")):")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                    Text(model.t("settings.key_instructions_1", fallback: "• When set, client requests must include Authorization: Bearer <API_KEY>."))
                        .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    Text(model.t("settings.key_instructions_2", fallback: "• If left empty, gateway operates in no-auth local mode for zero-friction setup."))
                        .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                }
                .padding(11)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme).opacity(0.6)))
                .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.borderSubtle(scheme), lineWidth: 1))
            }

            // Allow LAN Access
            innerCard {
                HStack {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 7) {
                            Image(systemName: "globe").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.violetSoft)
                            Text(model.t("settings.lbl_allow_lan", fallback: "Allow LAN Access (Inference APIs Only)")).font(.system(size: 13, weight: .bold))
                        }
                        Text(model.t("settings.allow_lan_hint", fallback: "Listen on 0.0.0.0 to allow LAN devices to call /v1/*, /v1beta/*, and /models endpoints (Dashboard UI and /api/* remain localhost-only)."))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    LapwingSwitch(
                        isOn: Binding(
                            get: { allowLan },
                            set: { val in
                                allowLan = val
                                Task { await saveInstantLan(val) }
                            }
                        ),
                        activeColor: LapwingTheme.violet
                    )
                }

                if allowLan {
                    let lanBase = model.config?.lan?.lanURL ?? "http://\(model.config?.lan?.localIP ?? "192.168.1.x"):\(port)"
                    HStack(spacing: 10) {
                        lanEndpointTile("OpenAI / Responses Base URL", "\(lanBase)/v1")
                        lanEndpointTile("Anthropic / Gemini Base URL", lanBase)
                    }
                }
            }
        }
    }

    private func presetChip(_ label: String, _ value: String, highlightEmpty: Bool = false) -> some View {
        let active = proxyURL == value && (highlightEmpty || !value.isEmpty)
        return Button(label) {
            proxyURL = value
            isDirty = true
        }
        .buttonStyle(.plain)
        .font(.system(size: 11, weight: active ? .semibold : .medium, design: .monospaced))
        .foregroundStyle(active ? LapwingTheme.violetSoft : LapwingTheme.text700(scheme))
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(Capsule().fill(active ? LapwingTheme.tint100(LapwingTheme.violet500, scheme) : LapwingTheme.panel(scheme)))
        .overlay(Capsule().strokeBorder(active ? LapwingTheme.violet500 : LapwingTheme.border(scheme), lineWidth: 1))
    }

    private func lanEndpointTile(_ title: String, _ url: String) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                Text(url).font(.system(size: 11.5, weight: .semibold, design: .monospaced)).textSelection(.enabled)
            }
            Spacer()
            Button { model.copyToClipboard(url); showToast(.success, "Copied LAN URL") } label: {
                Image(systemName: "doc.on.doc").foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            .buttonStyle(.plain)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    // MARK: - 10c Data & Backup

    private var backupPane: some View {
        let dbPath = model.config?.config.dbPath ?? "~/.lapwing/gateway.db"
        let totalReq = model.stats?.totalRequests ?? 0
        return VStack(alignment: .leading, spacing: 14) {
            sectionHeader(model.t("settings.sec_storage", fallback: "Data & Backup"), hint: model.t("settings.auto_save_tip", fallback: "Click 'Save Settings' in top right after making changes"))
            Divider().background(LapwingTheme.borderSubtle(scheme))

            // SQLite Database Card
            innerCard {
                HStack {
                    HStack(spacing: 7) {
                        Image(systemName: "cylinder.split.1x2").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.violetSoft)
                        Text(model.t("settings.lbl_db_path", fallback: "SQLite Database Path")).font(.system(size: 13, weight: .bold))
                    }
                    Spacer()
                    HStack(spacing: 6) {
                        Text(LapwingTheme.shortenHomePath(dbPath))
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        Button { model.copyToClipboard(dbPath); showToast(.success, model.t("common.copied", fallback: "Copied DB path")) } label: {
                            Image(systemName: "doc.on.doc").font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                        }
                        .buttonStyle(.plain)
                    }
                    .padding(.horizontal, 9).padding(.vertical, 4)
                    .background(RoundedRectangle(cornerRadius: 7).fill(LapwingTheme.panel(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }

                Text(model.t("settings.db_desc", fallback: "High-concurrency SQLite WAL mode storing all request logs, tokens, and routing metrics."))
                    .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))

                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("settings.total_logged_requests", fallback: "Total Recorded Requests")).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                        Text(NumberFormatter.localizedString(from: NSNumber(value: totalReq), number: .decimal))
                            .font(.system(size: 18, weight: .bold, design: .monospaced))
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.panel(scheme).opacity(0.65)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.t("settings.db_driver", fallback: "Storage Engine")).font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                        Text("SQLite 3 (WAL Mode)")
                            .font(.system(size: 13.5, weight: .bold, design: .monospaced))
                            .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.emerald, scheme))
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.panel(scheme).opacity(0.65)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                }

                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("settings.log_retention_title", fallback: "Auto Log Retention")).font(.system(size: 12.5, weight: .bold))
                        Text(model.t("settings.log_retention_desc", fallback: "Automatically prune request logs older than this period to prevent unbounded DB growth"))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Picker("", selection: Binding(
                        get: { logRetentionDays },
                        set: { days in
                            logRetentionDays = days
                            Task { await saveInstantRetention(days) }
                        }
                    )) {
                        Text(model.t("settings.retention_30d", fallback: "Last 30 Days")).tag(30)
                        Text(model.t("settings.retention_90d", fallback: "Last 90 Days")).tag(90)
                        Text(model.t("settings.retention_180d", fallback: "Last 180 Days")).tag(180)
                        Text(model.t("settings.retention_365d", fallback: "Last 365 Days (Recommended)")).tag(365)
                        Text(model.t("settings.retention_forever", fallback: "Unlimited")).tag(0)
                    }
                    .pickerStyle(.menu)
                    .frame(width: 230)
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))

                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("settings.maintain_logs", fallback: "Log Maintenance")).font(.system(size: 12.5, weight: .bold))
                        Text(model.t("settings.maintain_logs_desc", fallback: "Clean up historical logs to free up local disk space"))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showClearLogsConfirm = true } label: {
                        Label(model.t("settings.btn_clear_logs", fallback: "Clear All Request Logs"), systemImage: "trash")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle(tint: LapwingTheme.rose))
                }
            }

            // Encrypted Backup & Migration Card
            innerCard {
                HStack(spacing: 7) {
                    Image(systemName: "shield.lefthalf.filled").font(.system(size: 12.5)).foregroundStyle(LapwingTheme.violetSoft)
                    Text(model.t("settings.backup_title", fallback: "Encrypted Backup & Migration")).font(.system(size: 13, weight: .bold))
                }
                Text(model.t("settings.backup_desc", fallback: "Export providers, credentials, and gateway policies to a portable encrypted file, or restore onto another machine."))
                    .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))

                // Export sub-card
                VStack(alignment: .leading, spacing: 11) {
                    HStack(spacing: 6) {
                        Image(systemName: "arrow.down.doc").font(.system(size: 12)).foregroundStyle(LapwingTheme.violetSoft)
                        Text(model.t("settings.backup_export_title", fallback: "Export Backup")).font(.system(size: 12.5, weight: .bold))
                    }
                    Text(model.t("settings.backup_export_desc", fallback: "Package providers, model statuses, and routing policies into a portable .lapwing-backup file."))
                        .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))

                    HStack {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(model.t("settings.backup_include_secrets", fallback: "Include sensitive API Keys & credentials")).font(.system(size: 12, weight: .semibold))
                            HStack(spacing: 4) {
                                Image(systemName: "lock").font(.system(size: 10)).foregroundStyle(LapwingTheme.emerald)
                                Text(model.t("settings.backup_security_note", fallback: "Protected with AES-256-GCM + PBKDF2-SHA256 encryption when a passphrase is provided."))
                                    .font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                        }
                        Spacer()
                        LapwingSwitch(isOn: $includeSecrets, activeColor: LapwingTheme.violet)
                    }
                    .padding(11)
                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme).opacity(0.65)))
                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    VStack(alignment: .leading, spacing: 5) {
                        let passPlaceholder = includeSecrets
                            ? model.t("settings.backup_passphrase_placeholder_req", fallback: "Enter passphrase (min 4 characters)")
                            : model.t("settings.backup_passphrase_placeholder_opt", fallback: "Optional passphrase (leave blank for unencrypted JSON)")
                        HStack {
                            Text(model.t("settings.backup_passphrase_label", fallback: "Encryption Passphrase")).font(.system(size: 11.5, weight: .semibold))
                            Spacer()
                            StatusPill(
                                text: includeSecrets
                                    ? model.t("settings.backup_passphrase_required_tag", fallback: "Required · min 4 chars")
                                    : model.t("settings.backup_passphrase_optional_tag", fallback: "Optional"),
                                color: includeSecrets ? LapwingTheme.violet500 : LapwingTheme.text400(scheme)
                            )
                        }
                        HStack {
                            Group {
                                if showExportPass {
                                    TextField(passPlaceholder, text: $exportPassphrase)
                                } else {
                                    SecureField(passPlaceholder, text: $exportPassphrase)
                                }
                            }
                            .textFieldStyle(.plain)
                            .font(.system(size: 12, design: .monospaced))
                            Button { showExportPass.toggle() } label: {
                                Image(systemName: showExportPass ? "eye.slash" : "eye").foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .buttonStyle(.plain)
                        }
                        .padding(.horizontal, 11).padding(.vertical, 8)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.panel(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }

                    HStack {
                        Spacer()
                        Button {
                            Task { await performExport() }
                        } label: {
                            Label(exportBusy ? model.t("settings.backup_exporting", fallback: "Exporting…") : model.t("settings.backup_export_btn", fallback: "Export Backup (.lapwing-backup)"), systemImage: "square.and.arrow.down")
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .disabled(exportBusy || (includeSecrets && exportPassphrase.count < 4) || (!includeSecrets && !exportPassphrase.isEmpty && exportPassphrase.count < 4))
                    }
                }
                .padding(14)
                .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.panel(scheme).opacity(0.45)))
                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                // Import & Restore sub-card
                VStack(alignment: .leading, spacing: 11) {
                    HStack(spacing: 6) {
                        Image(systemName: "arrow.up.doc").font(.system(size: 12)).foregroundStyle(LapwingTheme.violetSoft)
                        Text(model.t("settings.backup_import_title", fallback: "Import & Restore")).font(.system(size: 12.5, weight: .bold))
                    }

                    HStack(spacing: 8) {
                        Button(model.t("settings.backup_select_file", fallback: "Choose Backup File…")) { chooseBackupFile() }
                            .buttonStyle(SecondaryGhostButtonStyle())
                        if !importFileName.isEmpty {
                            Text(importFileName).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(LapwingTheme.text700(scheme))
                        }
                        Spacer()
                    }

                    if !importContent.isEmpty {
                        HStack(spacing: 8) {
                            SecureField(model.t("settings.backup_decrypt_passphrase_placeholder", fallback: "Decryption passphrase (if encrypted)"), text: $importPassphrase)
                                .textFieldStyle(.plain)
                                .font(.system(size: 12, design: .monospaced))
                                .padding(.horizontal, 10).padding(.vertical, 7)
                                .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.panel(scheme)))
                                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                            Button(model.t("settings.backup_decrypt_preview_btn", fallback: "Preview Backup")) { Task { await previewSelectedBackup() } }
                                .buttonStyle(SecondaryGhostButtonStyle())
                        }
                    }

                    if let p = backupPreview {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                StatusPill(text: p.valid ? model.t("settings.backup_preview_title", fallback: "Valid Backup") : model.t("common.error", fallback: "Invalid"), color: p.valid ? LapwingTheme.emerald : LapwingTheme.rose)
                                Text("\(p.providerCount ?? 0) \(model.t("settings.backup_preview_providers_count", fallback: "providers"))").font(.system(size: 11.5, weight: .semibold))
                                if let def = p.defaultModel {
                                    Text("· default: \(def)").font(.system(size: 11, design: .monospaced)).foregroundStyle(LapwingTheme.mutedText(scheme))
                                }
                            }
                            HStack(spacing: 10) {
                                importModeRadio("merge", model.t("settings.backup_mode_merge_title", fallback: "Merge"), model.t("settings.backup_mode_merge_desc", fallback: "Add/update providers from backup without wiping others."))
                                importModeRadio("replace", model.t("settings.backup_mode_replace_title", fallback: "Replace"), model.t("settings.backup_mode_replace_desc", fallback: "Replace all existing providers with this backup."))
                            }
                            HStack {
                                Spacer()
                                Button(importBusy ? model.t("settings.backup_importing", fallback: "Importing…") : model.t("settings.backup_import_confirm_btn", fallback: "Confirm & Import")) {
                                    if importMode == "replace" {
                                        showReplaceConfirm = true
                                    } else {
                                        Task { await performImport() }
                                    }
                                }
                                .buttonStyle(PrimaryVioletButtonStyle())
                                .disabled(importBusy)
                            }
                        }
                        .padding(11)
                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                    }
                }
                .padding(14)
                .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.panel(scheme).opacity(0.45)))
                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
            }
        }
    }

    private func importModeRadio(_ id: String, _ title: String, _ subtitle: String) -> some View {
        let active = importMode == id
        return Button { importMode = id } label: {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle().strokeBorder(active ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1.5)
                        .frame(width: 13, height: 13)
                        .overlay(Circle().fill(active ? LapwingTheme.violet : Color.clear).frame(width: 6.5, height: 6.5))
                    Text(title).font(.system(size: 11.5, weight: .bold))
                }
                Text(subtitle).font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
            }
            .padding(9)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.tint50(LapwingTheme.violet500, scheme) : LapwingTheme.panel(scheme)))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(active ? LapwingTheme.violet500 : LapwingTheme.border(scheme), lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    // MARK: - 10d About

    private var aboutPane: some View {
        let platform = "\(model.health?.hostOs ?? "darwin") / \(model.health?.hostArch ?? "amd64")"
        let rawCommit = (model.health?.commit ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let commit = rawCommit.isEmpty ? "—" : rawCommit
        let runtime = goRuntime.isEmpty ? "Rust / SwiftUI" : goRuntime
        let rawBuildTime = (model.health?.buildTime ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let buildTime = rawBuildTime.isEmpty ? "—" : rawBuildTime
        let online = model.health?.status == "ok" || model.health?.status == "healthy" || model.health != nil
        let pendingRestart = model.health?.pendingRestart ?? model.config?.pendingRestart ?? false
        let paused = model.health?.paused ?? model.stats?.paused ?? false

        return VStack(alignment: .leading, spacing: 14) {
            Text(model.t("settings.sec_about", fallback: "About")).font(.system(size: 15, weight: .bold))
            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Brand card
            HStack(spacing: 14) {
                if let img = LapwingTheme.loadAppIcon() {
                    Image(nsImage: img)
                        .resizable()
                        .scaledToFit()
                        .frame(width: 44, height: 44)
                        .clipShape(RoundedRectangle(cornerRadius: 11, style: .continuous))
                } else {
                    ZStack {
                        RoundedRectangle(cornerRadius: 11).fill(Color.white)
                        Image(systemName: "bird.fill").font(.system(size: 22)).foregroundStyle(LapwingTheme.brandBlueLight)
                    }
                    .frame(width: 44, height: 44)
                }

                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 8) {
                        HStack(spacing: 0) {
                            Text("Open").font(.system(size: 15, weight: .bold)).foregroundStyle(LapwingTheme.text900(scheme))
                            Text("Lapwing").font(.system(size: 15, weight: .bold)).foregroundStyle(LapwingTheme.brandBlue)
                        }
                        StatusPill(text: versionLabel, color: LapwingTheme.violet500)
                    }
                    Text(model.t("settings.about_desc", fallback: "Local unified AI gateway for coding agents and OpenAI / Anthropic / Gemini clients"))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }

                Spacer()

                let statusText: String = !online
                    ? model.t("common.offline", fallback: "Daemon Offline")
                    : (pendingRestart
                        ? model.t("settings.runtime_pending_restart", fallback: "Restart Required")
                        : (paused
                            ? model.t("nav.paused", fallback: "Paused")
                            : model.t("settings.runtime_online", fallback: "Core Daemon Online")))
                let statusColor: Color = !online
                    ? LapwingTheme.rose
                    : (pendingRestart || paused ? LapwingTheme.amber : LapwingTheme.emerald)
                StatusPill(
                    text: statusText,
                    color: statusColor,
                    dot: true
                )
            }
            .padding(16)
            .background(RoundedRectangle(cornerRadius: 12).fill(LapwingTheme.surface(scheme).opacity(0.6)))
            .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

            // 3x2 Info grid
            LazyVGrid(columns: [GridItem(.flexible(), spacing: 10), GridItem(.flexible(), spacing: 10), GridItem(.flexible(), spacing: 10)], spacing: 10) {
                aboutTile(model.t("settings.about_version", fallback: "Version"), versionLabel)
                aboutTile(model.t("settings.about_platform", fallback: "Platform"), platform)
                aboutTile(model.t("settings.about_commit", fallback: "Commit"), commit)
                aboutTile(model.t("settings.about_runtime", fallback: "Runtime"), runtime)
                aboutTile(model.t("settings.about_build_time", fallback: "Build Time"), buildTime)
                aboutTile(model.t("settings.about_endpoint", fallback: "Gateway Endpoint"), gatewayBaseURL)
            }

            // Action row
            HStack(spacing: 10) {
                Button {
                    let info = "OpenLapwing \(versionLabel) (\(platform)) commit=\(commit) runtime=\(runtime) build=\(buildTime) endpoint=\(gatewayBaseURL)"
                    model.copyToClipboard(info)
                    showToast(.success, model.t("common.copied", fallback: "Copied version info"))
                } label: {
                    Label(model.t("settings.about_copy_info", fallback: "Copy version info"), systemImage: "doc.on.doc")
                }
                .buttonStyle(SecondaryGhostButtonStyle())

                Button {
                    if let url = URL(string: "https://openlapwing.org") { NSWorkspace.shared.open(url) }
                } label: {
                    Label(model.t("settings.about_website", fallback: "OpenLapwing.org"), systemImage: "globe")
                }
                .buttonStyle(SecondaryGhostButtonStyle())
                Spacer()
            }

            // Dismissible amber Star on GitHub banner
            if !starDismissed {
                HStack(spacing: 12) {
                    Image(systemName: "star.fill")
                        .font(.system(size: 14))
                        .foregroundStyle(LapwingTheme.amber)
                    Text(model.t("settings.about_star_prompt", fallback: "If OpenLapwing helps your workflow, please give it a Star on GitHub — it really helps!"))
                        .font(.system(size: 12))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Spacer()
                    Button {
                        if let url = URL(string: "https://github.com/OpenLapwing/openlapwing") { NSWorkspace.shared.open(url) }
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "star")
                            Text(model.t("settings.about_star_cta", fallback: "Star on GitHub"))
                            Image(systemName: "arrow.up.right.square").font(.system(size: 10.5))
                        }
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(LapwingTheme.amber300)
                        .padding(.horizontal, 11)
                        .padding(.vertical, 6)
                        .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.tint100(LapwingTheme.amber, scheme)))
                        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 1))
                    }
                    .buttonStyle(.plain)

                    Button {
                        starDismissed = true
                        UserDefaults.standard.set(true, forKey: "LAPWING_STAR_DISMISSED")
                    } label: {
                        Image(systemName: "xmark").font(.system(size: 11, weight: .bold)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 12)
                .background(RoundedRectangle(cornerRadius: 11).fill(LapwingTheme.tint50(LapwingTheme.amber, scheme)))
                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(LapwingTheme.tint200(LapwingTheme.amber, scheme), lineWidth: 1))
            }
        }
    }

    private func aboutTile(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
            Text(value)
                .font(.system(size: 12, weight: .bold, design: .monospaced))
                .foregroundStyle(LapwingTheme.text900(scheme))
                .lineLimit(1)
                .truncationMode(.middle)
                .textSelection(.enabled)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme).opacity(0.6)))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    // MARK: - Helpers

    private func localizedSectionTitle(_ item: SettingsSection) -> String {
        switch item {
        case .general: return model.t("settings.sec_general", fallback: item.title)
        case .network: return model.t("settings.sec_network", fallback: item.title)
        case .backup: return model.t("settings.sec_storage", fallback: item.title)
        case .about: return model.t("settings.sec_about", fallback: item.title)
        }
    }

    private func sectionHeader(_ title: String, hint: String) -> some View {
        HStack {
            Text(title).font(.system(size: 15, weight: .bold))
            Spacer()
            Text(hint).font(.system(size: 11.5)).foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    private func innerCard<Content: View>(@ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 11) {
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(LapwingTheme.surface(scheme).opacity(0.45)))
        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
    }

    private func consumePendingSection() {
        guard let pending = model.pendingSettingsSection else { return }
        switch pending {
        case "about": section = .about
        case "storage", "backup": section = .backup
        case "network": section = .network
        case "general": section = .general
        default: return
        }
        model.pendingSettingsSection = nil
    }

    private func resolvePlainGatewayKey() async -> String? {
        if !apiKey.contains("•") {
            return apiKey
        }
        do {
            let plain = try await model.admin.revealProviderSecret("__gateway__")
            if !plain.isEmpty && !plain.contains("•") {
                suppressDirtyTracking = true
                apiKey = plain
                suppressDirtyTracking = false
                return plain
            }
        } catch {
            // Surface caller-provided toast
        }
        return nil
    }

    private func loadFromConfig() {
        guard let cfg = model.config?.config else { return }
        suppressDirtyTracking = true
        port = cfg.port ?? model.health?.port ?? "8399"
        proxyURL = cfg.proxyURL ?? ""
        apiKey = cfg.apiKey ?? ""
        allowLan = cfg.allowLan ?? false
        logRetentionDays = cfg.logRetentionDays ?? 365
        launchAtLogin = cfg.launchAtLogin ?? false
        minimizeToTray = cfg.minimizeToTray ?? true
        verboseLogging = cfg.verboseLogging ?? false
        suppressDirtyTracking = false
        isDirty = false
    }

    private func saveInstantPrefs() async {
        guard var cfg = model.config?.config else { return }
        cfg.launchAtLogin = launchAtLogin
        cfg.minimizeToTray = minimizeToTray
        cfg.verboseLogging = verboseLogging
        let ok = await model.saveDeviceConfig(cfg)
        if ok { showToast(.success, "Preferences updated") }
    }

    private func saveInstantLan(_ value: Bool) async {
        guard var cfg = model.config?.config else { return }
        cfg.allowLan = value
        let ok = await model.saveDeviceConfig(cfg)
        if ok {
            showToast(.success, model.t("settings.saved_success", fallback: "Settings saved successfully!"))
        } else {
            showToast(.error, model.errorMessage ?? model.t("common.error", fallback: "Failed to save settings"))
        }
    }

    private func saveInstantRetention(_ days: Int) async {
        guard var cfg = model.config?.config else { return }
        cfg.logRetentionDays = days
        let ok = await model.saveDeviceConfig(cfg)
        if ok {
            showToast(.success, model.t("settings.saved_success", fallback: "Settings saved successfully!"))
        } else {
            showToast(.error, model.errorMessage ?? model.t("common.error", fallback: "Failed to save settings"))
        }
    }

    private func saveSettings() async {
        guard var cfg = model.config?.config else { return }
        let trimmedPort = port.trimmingCharacters(in: .whitespaces)
        guard let portNum = Int(trimmedPort), (1...65535).contains(portNum) else {
            showToast(.error, model.t("settings.port_invalid", fallback: "Port must be an integer between 1 and 65535"))
            return
        }
        saving = true
        defer { saving = false }
        cfg.port = String(portNum)
        cfg.proxyURL = proxyURL.trimmingCharacters(in: .whitespaces)
        cfg.apiKey = apiKey.trimmingCharacters(in: .whitespaces)
        cfg.allowLan = allowLan
        cfg.logRetentionDays = logRetentionDays
        cfg.launchAtLogin = launchAtLogin
        cfg.minimizeToTray = minimizeToTray
        cfg.verboseLogging = verboseLogging
        let ok = await model.saveDeviceConfig(cfg)
        if ok {
            isDirty = false
            showAPIKey = false
            showToast(.success, model.t("settings.saved_success", fallback: "Settings saved successfully!"))
        } else {
            showToast(.error, model.errorMessage ?? model.t("common.error", fallback: "Failed to save settings"))
        }
    }

    private func testProxy() async {
        testingProxy = true
        defer { testingProxy = false }
        proxyTestBanner = nil
        do {
            let res = try await model.admin.proxyTest(proxyURL: proxyURL.trimmingCharacters(in: .whitespaces))
            let ok = res["success"]?.stringValue == "true"
            let msg = res["message"]?.stringValue ?? (ok ? "Proxy connected" : "Proxy test failed")
            let lat = res["latency_ms"]?.stringValue
            proxyTestBanner = (ok, lat.map { "\(msg) (\($0) ms)" } ?? msg)
        } catch {
            proxyTestBanner = (false, error.localizedDescription)
        }
    }

    private func generateStrongKey() -> String {
        var bytes = [UInt8](repeating: 0, count: 24)
        _ = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        return "lpw-" + bytes.map { String(format: "%02x", $0) }.joined()
    }

    private func applyLaunchAtLogin(_ enable: Bool) {
        if #available(macOS 13.0, *) {
            do {
                if enable {
                    try SMAppService.mainApp.register()
                } else {
                    try SMAppService.mainApp.unregister()
                }
            } catch {
                // Ignore in non-bundled dev builds
            }
        }
    }

    private func performExport() async {
        exportBusy = true
        defer { exportBusy = false }
        guard let res = await model.exportBackup(passphrase: exportPassphrase, includeSecrets: includeSecrets) else {
            showToast(.error, model.errorMessage ?? "Export failed")
            return
        }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = res.filename
        if panel.runModal() == .OK, let url = panel.url {
            do {
                try res.content.write(to: url, atomically: true, encoding: .utf8)
                showToast(.success, "Exported \(url.lastPathComponent)")
            } catch {
                showToast(.error, error.localizedDescription)
            }
        }
    }

    private func chooseBackupFile() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        if panel.runModal() == .OK, let url = panel.url {
            if let text = try? String(contentsOf: url, encoding: .utf8) {
                importContent = text
                importFileName = url.lastPathComponent
                backupPreview = nil
            }
        }
    }

    private func previewSelectedBackup() async {
        backupPreview = await model.previewBackup(content: importContent, passphrase: importPassphrase)
        if backupPreview == nil {
            showToast(.error, model.errorMessage ?? "Failed to preview backup")
        }
    }

    private func performImport() async {
        importBusy = true
        defer { importBusy = false }
        do {
            let res = try await model.admin.backupImport(
                content: importContent,
                passphrase: importPassphrase,
                mode: importMode,
                applyDeviceSettings: false
            )
            showToast(.success, res.message ?? "Backup imported")
            backupPreview = nil
            importContent = ""
            importFileName = ""
            await model.reloadAll()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func fetchRuntimeInfo() async {
        var req = URLRequest(url: model.admin.baseURL.appendingPathComponent("/api/health"))
        if let tok = model.admin.readAdminToken() {
            req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token")
        }
        if let (data, _) = try? await URLSession.shared.data(for: req),
           let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let gv = obj["go_version"] as? String {
            goRuntime = gv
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
