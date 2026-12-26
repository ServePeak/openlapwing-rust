import AppKit
import Foundation
import LapwingClient
import SwiftUI

// MARK: - Rich DTOs matching Go /api/skills & /api/skills/search

private struct SkillAgentColumn: Codable, Identifiable, Sendable {
    let id: String
    let name: String
    let dir: String?
    let detected: Bool?
}

private struct SkillCellDTO: Codable, Sendable {
    let present: Bool?
    let kind: String?
    let target: String?
    let broken: Bool?
    let path: String?
    let isSource: Bool?
    let isCopy: Bool?

    enum CodingKeys: String, CodingKey {
        case present, kind, target, broken, path
        case isSource = "is_source"
        case isCopy = "is_copy"
    }
}

private struct SkillRowDTO: Codable, Identifiable, Sendable {
    var id: String { name }
    let name: String
    let description: String?
    let source: String?
    let managedBy: String?
    let builtin: Bool?
    let cells: [String: SkillCellDTO]?

    enum CodingKeys: String, CodingKey {
        case name, description, source, builtin, cells
        case managedBy = "managed_by"
    }
}

private struct SkillsMatrixDTO: Codable, Sendable {
    let agents: [SkillAgentColumn]?
    let skills: [SkillRowDTO]?
    let builtinSkillName: String?
    let builtinSkillContent: String?

    enum CodingKeys: String, CodingKey {
        case agents, skills
        case builtinSkillName = "builtin_skill_name"
        case builtinSkillContent = "builtin_skill_content"
    }
}

private struct SkillSearchHitDTO: Codable, Identifiable, Sendable {
    var id: String { "\(source ?? "")::\(skillID ?? name ?? UUID().uuidString)" }
    let name: String?
    let source: String?
    let skillID: String?
    let installs: Int?
    let installable: Bool?

    enum CodingKeys: String, CodingKey {
        case name, source, installs, installable
        case skillID = "skill_id"
    }
}

private struct SkillPreviewItemDTO: Codable, Identifiable, Sendable {
    var id: String { name }
    let name: String
    let description: String?
}

private struct SkillPreviewResponseDTO: Codable, Sendable {
    let skills: [SkillPreviewItemDTO]?
}

struct SkillsView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    @State private var matrix: SkillsMatrixDTO?
    @State private var searchText = ""
    @State private var showFolders = false
    @State private var rescanning = false
    @State private var busyCellKey: String?
    @State private var toast: (kind: ToastPillView.Kind, text: String)?

    // Modals & Drawers
    @State private var showSkillMDModal = false
    @State private var uninstallTarget: SkillRowDTO?
    @State private var showInstallDrawer = false
    @State private var installTab = "registry"
    @State private var regQuery = ""
    @State private var regHits: [SkillSearchHitDTO] = []
    @State private var regSearching = false
    @State private var githubRepo = ""
    @State private var localMode = "folder"
    @State private var localPath = ""
    @State private var installAgents: Set<String> = []
    @State private var overwriteExisting = false
    @State private var installing = false
    @State private var previewing = false
    @State private var previewSkillsList: [SkillPreviewItemDTO] = []
    @State private var selectedPreviewNames: Set<String> = []
    @State private var unlinkConfirmTarget: (name: String, agentID: String)?

    private static let defaultAgents: [SkillAgentColumn] = [
        .init(id: "codex", name: "Codex", dir: "~/.codex/skills", detected: false),
        .init(id: "claude", name: "Claude Code", dir: "~/.claude/skills", detected: false),
        .init(id: "opencode", name: "OpenCode", dir: "~/.config/opencode/skills", detected: false),
        .init(id: "agy", name: "Antigravity CLI", dir: "~/.gemini/config/skills", detected: false),
        .init(id: "pi", name: "Pi", dir: "~/.pi/agent/skills", detected: false),
        .init(id: "openclaw", name: "OpenClaw", dir: "~/.openclaw/skills", detected: false),
        .init(id: "hermes", name: "Hermes", dir: "~/.hermes/skills", detected: false),
    ]

    private var agentColumns: [SkillAgentColumn] {
        if let cols = matrix?.agents, !cols.isEmpty { return cols }
        return Self.defaultAgents
    }

    private var allSkills: [SkillRowDTO] {
        matrix?.skills ?? []
    }

    private var filteredSkills: [SkillRowDTO] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else { return allSkills }
        return allSkills.filter {
            $0.name.lowercased().contains(q)
                || ($0.description ?? "").lowercased().contains(q)
                || ($0.source ?? "").lowercased().contains(q)
        }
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

            if showSkillMDModal {
                skillMDPreviewModal
            }
            if showInstallDrawer {
                installDrawer
            }
            if let target = uninstallTarget {
                CenteredModal(width: 440, onClose: { uninstallTarget = nil }) {
                    ConfirmDialogView(
                        title: model.t("skills.uninstall_title", fallback: "Uninstall Skill"),
                        subtitle: target.name,
                        description: model.t("skills.uninstall_desc", fallback: "Remove '\(target.name)' and all symlinks across agent skills folders? This cannot be undone.").replacingOccurrences(of: "{{name}}", with: target.name),
                        icon: "trash.fill",
                        confirmLabel: model.t("skills.uninstall_btn", fallback: "Uninstall"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .danger,
                        onConfirm: {
                            let name = target.name
                            uninstallTarget = nil
                            Task { await uninstallSkill(name) }
                        },
                        onCancel: { uninstallTarget = nil }
                    )
                }
            }
            if let unlink = unlinkConfirmTarget {
                CenteredModal(width: 440, onClose: { unlinkConfirmTarget = nil }) {
                    ConfirmDialogView(
                        title: model.t("skills.confirm_title", fallback: "Remove real folder?"),
                        subtitle: "\(unlink.name) · \(unlink.agentID)",
                        description: model.t("skills.confirm_desc", fallback: "This entry in \(unlink.agentID)'s skills folder is a real folder (not a symlink). Removing it permanently deletes that copy.").replacingOccurrences(of: "{{name}}", with: unlink.name).replacingOccurrences(of: "{{agent}}", with: unlink.agentID),
                        icon: "exclamationmark.triangle.fill",
                        confirmLabel: model.t("skills.confirm_btn", fallback: "Remove folder"),
                        cancelLabel: model.t("common.cancel", fallback: "Cancel"),
                        variant: .danger,
                        onConfirm: {
                            unlinkConfirmTarget = nil
                            Task { await toggleSkillCell(name: unlink.name, agentID: unlink.agentID, enable: false, confirm: true) }
                        },
                        onCancel: { unlinkConfirmTarget = nil }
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
        .onAppear { Task { await loadSkills() } }
    }

    // MARK: - Header

    private var headerRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(model.t("skills.title", fallback: "Skills"))
                .font(.system(size: 26, weight: .bold))
                .foregroundStyle(LapwingTheme.text900(scheme))
            Text(model.t("skills.page_subtitle", fallback: "Automatically detects the skills each agent already has — manage them in one place."))
                .font(.system(size: 12.5))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    // MARK: - Main Matrix Card

    private var matrixCard: some View {
        VStack(spacing: 0) {
            // Card Header
            HStack(spacing: 12) {
                Image(systemName: "sparkles")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(LapwingTheme.violetSoft)
                VStack(alignment: .leading, spacing: 2) {
                    Text(model.t("skills.title", fallback: "Skills"))
                        .font(.system(size: 14.5, weight: .bold))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    Text(model.t("skills.subtitle", fallback: "\(allSkills.count) skills detected").replacingOccurrences(of: "{{count}}", with: "\(allSkills.count)"))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
                Spacer()

                HStack(spacing: 8) {
                    HStack(spacing: 6) {
                        Image(systemName: "magnifyingglass")
                            .font(.system(size: 11.5))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                        TextField(model.t("skills.search", fallback: "Search skills..."), text: $searchText)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12))
                        if !searchText.isEmpty {
                            Button { searchText = "" } label: {
                                Image(systemName: "xmark.circle.fill").foregroundStyle(LapwingTheme.mutedText(scheme))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(width: 210)
                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                    Button {
                        Task { await rescan() }
                    } label: {
                        Label(rescanning ? model.t("common.loading", fallback: "Scanning…") : model.t("skills.refresh", fallback: "Rescan"), systemImage: "arrow.clockwise")
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    .disabled(rescanning)

                    Button {
                        installAgents = Set(agentColumns.filter { $0.detected == true }.map(\.id))
                        showInstallDrawer = true
                    } label: {
                        Label(model.t("skills.install_open", fallback: "Install Skill"), systemImage: "plus")
                    }
                    .buttonStyle(PrimaryVioletButtonStyle())
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 15)

            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Info Strip
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "info.circle")
                    .font(.system(size: 12.5))
                    .foregroundStyle(LapwingTheme.violetSoft)
                    .padding(.top, 1)
                VStack(alignment: .leading, spacing: 4) {
                    Text(model.t("skills.explain", fallback: "Tick = create a symlink in that agent's skills folder pointing to the same source folder (source path shown under each row); untick = remove only the link, leaving the source untouched. On systems without symlink support, Lapwing falls back to copying (copies do not auto-sync). Existing skills (including ones managed by CC Switch) are detected automatically without conflict."))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.text700(scheme))
                        .fixedSize(horizontal: false, vertical: true)

                    Button {
                        withAnimation(.easeInOut(duration: 0.15)) { showFolders.toggle() }
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: showFolders ? "chevron.down" : "chevron.right")
                                .font(.system(size: 9, weight: .bold))
                            Text(model.t("skills.where", fallback: "Where are the skills folders?"))
                                .font(.system(size: 11, weight: .semibold))
                        }
                        .foregroundStyle(LapwingTheme.violetSoft)
                    }
                    .buttonStyle(.plain)

                    if showFolders {
                        VStack(alignment: .leading, spacing: 3) {
                            ForEach(agentColumns) { col in
                                HStack(spacing: 8) {
                                    Text(col.name)
                                        .font(.system(size: 11, weight: .semibold))
                                        .frame(width: 115, alignment: .leading)
                                    Text(LapwingTheme.shortenHomePath(col.dir))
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
            .padding(.horizontal, 18)
            .padding(.vertical, 12)
            .background(LapwingTheme.tint50(LapwingTheme.violet500, scheme).opacity(0.65))

            Divider().background(LapwingTheme.borderSubtle(scheme))

            // Table Header
            HStack(spacing: 0) {
                Text(model.t("skills.col_skill", fallback: "Skill"))
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                    .frame(minWidth: 260, maxWidth: .infinity, alignment: .leading)

                ForEach(agentColumns) { col in
                    VStack(spacing: 1) {
                        Text(col.name)
                            .font(.system(size: 11, weight: .bold))
                            .foregroundStyle(LapwingTheme.text900(scheme))
                            .lineLimit(1)
                        if col.detected != true {
                            Text(model.t("skills.undetected", fallback: "Not detected"))
                                .font(.system(size: 9.5))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .lineLimit(1)
                        }
                    }
                    .frame(width: 84)
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 10)
            .background(LapwingTheme.surface(scheme).opacity(0.45))

            Divider().background(LapwingTheme.borderSubtle(scheme))

            if filteredSkills.isEmpty {
                VStack(spacing: 8) {
                    Text(model.t("skills.empty_title", fallback: "No skills found"))
                        .font(.system(size: 13, weight: .semibold))
                    Text(model.t("skills.empty_desc", fallback: "Install a skill from the Registry, GitHub, or a local folder."))
                        .font(.system(size: 11.5))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                }
                .padding(.vertical, 28)
                .frame(maxWidth: .infinity)
            } else {
                ForEach(filteredSkills) { skill in
                    skillRow(skill)
                    Divider().background(LapwingTheme.borderSubtle(scheme))
                }
            }

            // Footer Legend
            HStack(spacing: 16) {
                legendItem(icon: "link", color: LapwingTheme.text700(scheme), text: model.t("skills.kind_link", fallback: "link"))
                legendItem(icon: "folder", color: LapwingTheme.violetSoft, text: model.t("skills.kind_source", fallback: "source folder"))
                legendItem(icon: "doc.on.doc", color: LapwingTheme.amber, text: model.t("skills.kind_copy", fallback: "copy (no sync)"))
                legendItem(icon: "exclamationmark.triangle", color: LapwingTheme.rose, text: model.t("skills.kind_broken", fallback: "broken link"))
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

    private func skillRow(_ skill: SkillRowDTO) -> some View {
        let isBuiltin = skill.builtin == true
        return HStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 7) {
                    Text(skill.name)
                        .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(LapwingTheme.text900(scheme))
                    if isBuiltin {
                        StatusPill(text: model.t("skills.badge_builtin", fallback: "Built-in"), color: LapwingTheme.violet500)
                        Button(model.t("skills.view_builtin", fallback: "View")) { showSkillMDModal = true }
                            .buttonStyle(.plain)
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.violetSoft)
                    } else if let mgr = skill.managedBy, !mgr.isEmpty {
                        StatusPill(text: mgr, color: LapwingTheme.sky)
                    }

                    Spacer(minLength: 4)

                    if !isBuiltin {
                        Button(model.t("skills.update_btn", fallback: "Update")) { Task { await updateSkill(skill.name) } }
                            .buttonStyle(.plain)
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.text700(scheme))
                        Button(model.t("skills.uninstall_btn", fallback: "Uninstall")) { uninstallTarget = skill }
                            .buttonStyle(.plain)
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(LapwingTheme.rose)
                    }
                }
                if let desc = skill.description, !desc.isEmpty {
                    Text(desc)
                        .font(.system(size: 11))
                        .foregroundStyle(LapwingTheme.mutedText(scheme))
                        .lineLimit(1)
                }
                if let src = skill.source, !src.isEmpty {
                    Text(model.t("skills.source_label", fallback: "Source: \(src)").replacingOccurrences(of: "{{path}}", with: src))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(LapwingTheme.mutedText(scheme).opacity(0.85))
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }
            .padding(.trailing, 12)
            .frame(minWidth: 260, maxWidth: .infinity, alignment: .leading)

            ForEach(agentColumns) { col in
                let cell = skill.cells?[col.id]
                let present = cell?.present ?? false
                let broken = cell?.broken ?? false
                let isCopy = cell?.isCopy ?? false
                let isSource = cell?.isSource ?? false

                VStack(spacing: 2) {
                    LapwingSwitch(
                        isOn: Binding(
                            get: { present },
                            set: { on in
                                if !on && (isSource || isCopy) {
                                    unlinkConfirmTarget = (skill.name, col.id)
                                } else {
                                    Task { await toggleSkillCell(name: skill.name, agentID: col.id, enable: on) }
                                }
                            }
                        ),
                        activeColor: broken ? LapwingTheme.rose : (isCopy ? LapwingTheme.amber : LapwingTheme.emerald),
                        disabled: busyCellKey == "\(skill.name):\(col.id)",
                        width: 32,
                        height: 18
                    )
                    if broken {
                        Button(model.t("skills.kind_broken_fix", fallback: "broken · Fix")) {
                            Task { await relinkSkillCell(name: skill.name, agentID: col.id) }
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.rose, scheme))
                    } else if isCopy {
                        Button(model.t("skills.kind_copy_fix", fallback: "copy · Fix")) {
                            Task { await relinkSkillCell(name: skill.name, agentID: col.id) }
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(LapwingTheme.labelColor(LapwingTheme.amber, scheme))
                    } else if isSource {
                        Text(model.t("skills.kind_source", fallback: "source"))
                            .font(.system(size: 9, weight: .semibold))
                            .foregroundStyle(LapwingTheme.violetSoft)
                    } else if present {
                        Text(model.t("skills.kind_link", fallback: "link"))
                            .font(.system(size: 9, weight: .semibold))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                }
                .frame(width: 84)
            }
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 13)
        .background(isBuiltin ? LapwingTheme.tint50(LapwingTheme.violet500, scheme).opacity(0.42) : Color.clear)
    }

    private func legendItem(icon: String, color: Color, text: String) -> some View {
        HStack(spacing: 5) {
            Image(systemName: icon)
                .font(.system(size: 10.5, weight: .semibold))
                .foregroundStyle(color)
            Text(text)
                .font(.system(size: 11))
                .foregroundStyle(LapwingTheme.mutedText(scheme))
        }
    }

    // MARK: - SKILL.md Preview Modal

    private var skillMDPreviewModal: some View {
        let content = matrix?.builtinSkillContent ?? "# lapwing-multimodal\n\nGenerate images, TTS speech, audio transcriptions (STT), music, and video via your local OpenLapwing gateway."
        return CenteredModal(width: 640, onClose: { showSkillMDModal = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "doc.text.fill").foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("\(matrix?.builtinSkillName ?? "lapwing-multimodal") / SKILL.md")
                            .font(.system(size: 14, weight: .bold, design: .monospaced))
                        Text(model.t("skills.builtin_modal_desc", fallback: "Built-in multimodal skill definition"))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showSkillMDModal = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    Text(content)
                        .font(.system(size: 11.5, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(16)
                        .background(RoundedRectangle(cornerRadius: 10).fill(Color(hex: 0x0B0F16)))
                        .foregroundStyle(Color(hex: 0xE2E8F0))
                        .padding(18)
                }
                .frame(height: 380)

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack {
                    Button(model.t("skills.copy_skill_md", fallback: "Copy SKILL.md")) {
                        model.copyToClipboard(content)
                        showToast(.success, model.t("skills.copied_skill_md", fallback: "Copied SKILL.md"))
                    }
                    .buttonStyle(SecondaryGhostButtonStyle())
                    Spacer()
                    Button(model.t("common.close", fallback: "Close")) { showSkillMDModal = false }
                        .buttonStyle(PrimaryVioletButtonStyle())
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    // MARK: - Install Skill SlideOverDrawer (3 tabs: Registry, GitHub, Local)

    private var installDrawer: some View {
        let curatedRepos = [
            "anthropics/skills",
            "obra/superpowers",
            "vercel-labs/agent-skills",
        ]
        return SlideOverDrawer(width: 600, onClose: { showInstallDrawer = false }) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Image(systemName: "square.and.arrow.down.fill").foregroundStyle(LapwingTheme.violetSoft)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(model.t("skills.install_title", fallback: "Install Skill"))
                            .font(.system(size: 15, weight: .bold))
                        Text(model.t("skills.install_subtitle", fallback: "Install once into OpenLapwing and symlink to your chosen agents."))
                            .font(.system(size: 11)).foregroundStyle(LapwingTheme.mutedText(scheme))
                    }
                    Spacer()
                    Button { showInstallDrawer = false } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold)).foregroundStyle(LapwingTheme.mutedText(scheme)).padding(6)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20).padding(.vertical, 14)
                Divider().background(LapwingTheme.borderSubtle(scheme))

                // 3 Tabs
                HStack(spacing: 4) {
                    installTabBtn("registry", model.t("skills.tab_registry", fallback: "Registry"))
                    installTabBtn("github", model.t("skills.tab_github", fallback: "GitHub"))
                    installTabBtn("local", model.t("skills.tab_local", fallback: "Local"))
                }
                .padding(3)
                .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                .padding(.horizontal, 20)
                .padding(.vertical, 12)

                Divider().background(LapwingTheme.borderSubtle(scheme))

                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        if installTab == "registry" {
                            HStack(spacing: 8) {
                                TextField(model.t("skills.registry_placeholder", fallback: "Search skills registry (e.g. react, pdf, playwright)..."), text: $regQuery)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 12))
                                    .padding(9)
                                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                    .onSubmit { Task { await searchRegistry() } }
                                Button(regSearching ? model.t("common.loading", fallback: "Searching…") : model.t("skills.search_btn", fallback: "Search")) {
                                    Task { await searchRegistry() }
                                }
                                .buttonStyle(PrimaryVioletButtonStyle())
                                .disabled(regSearching || regQuery.trimmingCharacters(in: .whitespaces).isEmpty)
                            }

                            if regHits.isEmpty {
                                Text(model.t("skills.registry_empty", fallback: "Search community & official skill registries to install in one click."))
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    .padding(.vertical, 16)
                            } else {
                                ForEach(regHits) { hit in
                                    HStack {
                                        VStack(alignment: .leading, spacing: 2) {
                                            Text(hit.name ?? hit.skillID ?? "skill")
                                                .font(.system(size: 12.5, weight: .bold, design: .monospaced))
                                            HStack(spacing: 6) {
                                                Text(hit.source ?? "")
                                                    .font(.system(size: 10.5))
                                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                                if let inst = hit.installs, inst > 0 {
                                                    StatusPill(text: "\(LapwingTheme.formatCompact(inst)) installs", color: LapwingTheme.emerald)
                                                }
                                            }
                                        }
                                        Spacer()
                                        Button(model.t("skills.install_btn", fallback: "Install")) {
                                            Task { await installFromSource(type: "github", repo: hit.source ?? hit.name ?? "") }
                                        }
                                        .buttonStyle(PrimaryVioletButtonStyle())
                                        .disabled(installing)
                                    }
                                    .padding(11)
                                    .background(RoundedRectangle(cornerRadius: 10).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                }
                            }
                        } else if installTab == "github" {
                            VStack(alignment: .leading, spacing: 8) {
                                Text("GitHub Repository (owner/repo or URL)")
                                    .font(.system(size: 11.5, weight: .semibold))
                                TextField(model.t("skills.github_placeholder", fallback: "owner/repo or https://github.com/owner/repo"), text: $githubRepo)
                                    .textFieldStyle(.plain)
                                    .font(.system(size: 12, design: .monospaced))
                                    .padding(9)
                                    .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                                    .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))

                                Text(model.t("skills.curated_repos", fallback: "Curated repositories:"))
                                    .font(.system(size: 11))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                HStack(spacing: 6) {
                                    ForEach(curatedRepos, id: \.self) { repo in
                                        Button(repo) { githubRepo = repo }
                                            .buttonStyle(.plain)
                                            .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                            .foregroundStyle(LapwingTheme.text700(scheme))
                                            .padding(.horizontal, 9)
                                            .padding(.vertical, 5)
                                            .background(Capsule().fill(LapwingTheme.slate100(scheme)))
                                    }
                                }
                            }
                        } else {
                            VStack(alignment: .leading, spacing: 10) {
                                HStack(spacing: 4) {
                                    ForEach(["folder", "zip"], id: \.self) { mode in
                                        let active = localMode == mode
                                        Button(mode == "zip" ? model.t("skills.local_zip", fallback: "ZIP Archive") : model.t("skills.local_folder", fallback: "Folder")) { localMode = mode }
                                            .buttonStyle(.plain)
                                            .font(.system(size: 11.5, weight: .semibold))
                                            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
                                            .padding(.horizontal, 14)
                                            .padding(.vertical, 6)
                                            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.violet : LapwingTheme.surface(scheme)))
                                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(active ? LapwingTheme.violet : LapwingTheme.border(scheme), lineWidth: 1))
                                    }
                                }

                                HStack(spacing: 8) {
                                    TextField(localMode == "zip" ? "/path/to/skill.zip" : "/path/to/skill-folder", text: $localPath)
                                        .textFieldStyle(.plain)
                                        .font(.system(size: 12, design: .monospaced))
                                        .padding(9)
                                        .background(RoundedRectangle(cornerRadius: 9).fill(LapwingTheme.surface(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(LapwingTheme.border(scheme), lineWidth: 1))
                                    Button("Browse…") {
                                        let panel = NSOpenPanel()
                                        panel.canChooseDirectories = localMode == "folder"
                                        panel.canChooseFiles = localMode == "zip"
                                        if panel.runModal() == .OK, let url = panel.url {
                                            localPath = url.path
                                        }
                                    }
                                    .buttonStyle(SecondaryGhostButtonStyle())
                                }
                            }
                        }

                        if !previewSkillsList.isEmpty && (installTab == "github" || installTab == "local") {
                            Divider().background(LapwingTheme.borderSubtle(scheme))
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text("Discovered skills (\(selectedPreviewNames.count)/\(previewSkillsList.count))")
                                        .font(.system(size: 11.5, weight: .semibold))
                                    Spacer()
                                    Button(model.t("skills.btn_select_all", fallback: "Select all")) {
                                        selectedPreviewNames = Set(previewSkillsList.map(\.name))
                                    }
                                    .buttonStyle(.plain)
                                    .font(.system(size: 10.5, weight: .semibold))
                                    .foregroundStyle(LapwingTheme.violetSoft)
                                }
                                ForEach(previewSkillsList) { item in
                                    let on = selectedPreviewNames.contains(item.name)
                                    HStack(alignment: .top, spacing: 8) {
                                        LapwingCheckbox(checked: Binding(
                                            get: { on },
                                            set: { v in
                                                if v { selectedPreviewNames.insert(item.name) } else { selectedPreviewNames.remove(item.name) }
                                            }
                                        ))
                                        VStack(alignment: .leading, spacing: 1) {
                                            Text(item.name).font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                                            if let desc = item.description, !desc.isEmpty {
                                                Text(desc).font(.system(size: 10.5)).foregroundStyle(LapwingTheme.mutedText(scheme)).lineLimit(2)
                                            }
                                        }
                                        Spacer()
                                    }
                                    .padding(7)
                                    .background(RoundedRectangle(cornerRadius: 8).fill(LapwingTheme.surface(scheme)))
                                }
                            }
                        }

                        Divider().background(LapwingTheme.borderSubtle(scheme))

                        // Shared target agent pills + overwrite checkbox
                        VStack(alignment: .leading, spacing: 8) {
                            Text(model.t("skills.install_to_agents", fallback: "Target Agents")).font(.system(size: 11.5, weight: .semibold))
                            LazyVGrid(columns: [GridItem(.adaptive(minimum: 118), spacing: 6)], spacing: 6) {
                                ForEach(agentColumns) { col in
                                    let on = installAgents.contains(col.id)
                                    Button {
                                        if on { installAgents.remove(col.id) } else { installAgents.insert(col.id) }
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

                            HStack(spacing: 8) {
                                LapwingCheckbox(checked: $overwriteExisting)
                                Text(model.t("skills.install_overwrite", fallback: "Overwrite existing skill if name already exists"))
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(LapwingTheme.text700(scheme))
                            }
                            .padding(.top, 4)
                        }
                    }
                    .padding(20)
                }

                Divider().background(LapwingTheme.borderSubtle(scheme))
                HStack(spacing: 8) {
                    Button(model.t("common.cancel", fallback: "Cancel")) { showInstallDrawer = false }
                        .buttonStyle(SecondaryGhostButtonStyle())
                    Spacer()
                    if installTab == "github" {
                        Button(previewing ? model.t("common.loading", fallback: "Previewing…") : model.t("skills.scan_btn", fallback: "Preview")) {
                            Task { await previewSource(type: "github", input: githubRepo) }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .disabled(previewing || githubRepo.trimmingCharacters(in: .whitespaces).isEmpty)

                        Button(installing ? model.t("common.loading", fallback: "Installing…") : model.t("skills.install_btn", fallback: "Install from GitHub")) {
                            Task { await installFromSource(type: "github", repo: githubRepo) }
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .disabled(installing || githubRepo.trimmingCharacters(in: .whitespaces).isEmpty)
                    } else if installTab == "local" {
                        Button(previewing ? model.t("common.loading", fallback: "Previewing…") : model.t("skills.scan_btn", fallback: "Preview")) {
                            Task { await previewSource(type: localMode, input: localPath) }
                        }
                        .buttonStyle(SecondaryGhostButtonStyle())
                        .disabled(previewing || localPath.trimmingCharacters(in: .whitespaces).isEmpty)

                        Button(installing ? model.t("common.loading", fallback: "Installing…") : model.t("skills.install_btn", fallback: "Install Local")) {
                            Task { await installFromSource(type: localMode, repo: localPath) }
                        }
                        .buttonStyle(PrimaryVioletButtonStyle())
                        .disabled(installing || localPath.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                }
                .padding(.horizontal, 20).padding(.vertical, 12)
            }
        }
    }

    private func installTabBtn(_ id: String, _ title: String) -> some View {
        let active = installTab == id
        return Button(title) { installTab = id }
            .buttonStyle(.plain)
            .font(.system(size: 12, weight: active ? .semibold : .medium))
            .foregroundStyle(active ? .white : LapwingTheme.text700(scheme))
            .frame(maxWidth: .infinity)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 8).fill(active ? LapwingTheme.violet : Color.clear))
    }

    // MARK: - Networking

    private func makeRequest(method: String, path: String, query: [URLQueryItem] = [], body: Any? = nil) throws -> URLRequest {
        var comps = URLComponents(url: model.admin.baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)
        if !query.isEmpty { comps?.queryItems = query }
        var req = URLRequest(url: comps?.url ?? model.admin.baseURL.appendingPathComponent(path))
        req.httpMethod = method
        req.timeoutInterval = 30
        if let tok = model.admin.readAdminToken() {
            req.setValue(tok, forHTTPHeaderField: "X-Lapwing-Token")
        }
        if let body {
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        return req
    }

    private func loadSkills() async {
        await model.fetchSkills(reportError: false)
        if let req = try? makeRequest(method: "GET", path: "/api/skills"),
           let (data, _) = try? await URLSession.shared.data(for: req),
           let decoded = try? JSONDecoder().decode(SkillsMatrixDTO.self, from: data) {
            matrix = decoded
        }
    }

    private func rescan() async {
        rescanning = true
        defer { rescanning = false }
        await loadSkills()
        showToast(.success, "Rescanned skills folders")
    }

    private func toggleSkillCell(name: String, agentID: String, enable: Bool, confirm: Bool = false) async {
        busyCellKey = "\(name):\(agentID)"
        defer { busyCellKey = nil }
        do {
            _ = try await model.admin.toggleSkill(name: name, agentID: agentID, enabled: enable, confirm: confirm)
            showToast(.success, (enable ? model.t("skills.toast_enabled", fallback: "Linked \(name) to \(agentID)") : model.t("skills.toast_disabled", fallback: "Unlinked \(name) from \(agentID)")).replacingOccurrences(of: "{{name}}", with: name).replacingOccurrences(of: "{{agent}}", with: agentID))
            await loadSkills()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func relinkSkillCell(name: String, agentID: String) async {
        busyCellKey = "\(name):\(agentID)"
        defer { busyCellKey = nil }
        do {
            _ = try await model.admin.relinkSkill(name: name, agentID: agentID)
            showToast(.success, model.t("skills.toast_relinked", fallback: "Relinked \(name) for \(agentID)").replacingOccurrences(of: "{{name}}", with: name).replacingOccurrences(of: "{{agent}}", with: agentID))
            await loadSkills()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func previewSource(type: String, input: String) async {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        previewing = true
        defer { previewing = false }
        do {
            let data: Data
            if type == "zip" {
                data = try await model.admin.previewSkillsZip(fileURL: URL(fileURLWithPath: trimmed))
            } else {
                data = try await model.admin.previewSkills(sourceType: type == "folder" ? "local" : type, input: trimmed)
            }
            let decoded = try JSONDecoder().decode(SkillPreviewResponseDTO.self, from: data)
            let list = decoded.skills ?? []
            previewSkillsList = list
            selectedPreviewNames = Set(list.map(\.name))
            showToast(.success, "Found \(list.count) skill\(list.count == 1 ? "" : "s")")
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func updateSkill(_ name: String) async {
        do {
            _ = try await model.admin.updateSkill(name: name)
            showToast(.success, model.t("skills.toast_updated", fallback: "Updated \(name)").replacingOccurrences(of: "{{name}}", with: name))
            await loadSkills()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func uninstallSkill(_ name: String) async {
        do {
            _ = try await model.admin.uninstallSkill(name: name)
            showToast(.success, model.t("skills.toast_uninstalled", fallback: "Uninstalled \(name)").replacingOccurrences(of: "{{name}}", with: name))
            await loadSkills()
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func searchRegistry() async {
        regSearching = true
        defer { regSearching = false }
        do {
            let req = try makeRequest(method: "GET", path: "/api/skills/search", query: [
                URLQueryItem(name: "q", value: regQuery),
                URLQueryItem(name: "limit", value: "20")
            ])
            let (data, _) = try await URLSession.shared.data(for: req)
            struct Wrap: Codable { let skills: [SkillSearchHitDTO]? }
            regHits = (try? JSONDecoder().decode(Wrap.self, from: data).skills) ?? []
        } catch {
            showToast(.error, error.localizedDescription)
        }
    }

    private func installFromSource(type: String, repo: String) async {
        let trimmed = repo.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        installing = true
        defer { installing = false }
        do {
            let sel = previewSkillsList.isEmpty ? [] : Array(selectedPreviewNames)
            if type == "zip" {
                _ = try await model.admin.installSkillsZip(
                    fileURL: URL(fileURLWithPath: trimmed),
                    selected: sel,
                    agents: Array(installAgents),
                    overwrite: overwriteExisting
                )
            } else {
                _ = try await model.admin.installSkill(
                    sourceType: type == "folder" ? "local" : type,
                    input: trimmed,
                    selected: sel,
                    agents: Array(installAgents),
                    overwrite: overwriteExisting
                )
            }
            previewSkillsList = []
            selectedPreviewNames = []
            showInstallDrawer = false
            showToast(.success, "Installed skill from \(trimmed)")
            await loadSkills()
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
