import LapwingClient
import SwiftUI

struct ContentView: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme
    @State private var visitedTabs: Set<DashboardTab> = [.overview]

    var body: some View {
        ZStack(alignment: .top) {
            HStack(spacing: 0) {
                BrandedSidebar()
                Rectangle()
                    .fill(LapwingTheme.border(scheme))
                    .frame(width: 1)

                detailView
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                    .background(LapwingTheme.canvas(scheme))
            }

            // Global floating top-center toast matching `App.tsx` (3s auto-dismiss)
            if let err = model.errorMessage {
                ToastPillView(kind: .error, text: err) {
                    model.errorMessage = nil
                }
                .padding(.top, 14)
                .transition(.move(edge: .top).combined(with: .opacity))
                .zIndex(999)
            } else if let msg = model.statusMessage {
                ToastPillView(kind: .success, text: msg) {
                    model.statusMessage = nil
                }
                .padding(.top, 14)
                .transition(.move(edge: .top).combined(with: .opacity))
                .zIndex(999)
            }
        }
        .background(LapwingTheme.canvas(scheme))
        .animation(.easeOut(duration: 0.16), value: model.errorMessage != nil)
        .animation(.easeOut(duration: 0.16), value: model.statusMessage != nil)
        .onAppear {
            visitedTabs.insert(model.selectedTab)
        }
        .onChange(of: model.selectedTab) { _, next in
            visitedTabs.insert(next)
            Task { await model.ensureTabLoaded(next) }
        }
        .onReceive(NotificationCenter.default.publisher(for: .lapwingOpenSettings)) { _ in
            model.selectedTab = .settings
        }
        .onReceive(NotificationCenter.default.publisher(for: .lapwingNavigateTab)) { note in
            if let tab = note.object as? DashboardTab {
                model.selectedTab = tab
            }
        }
    }

    /// Lazy-mount each tab only when first visited, then keep it alive so
    /// switching back is instantaneous with preserved state and zero re-fetches.
    @ViewBuilder
    private var detailView: some View {
        ZStack {
            tabContent(.overview)
            tabContent(.providers)
            tabContent(.models)
            tabContent(.routes)
            tabContent(.agents)
            tabContent(.mcp)
            tabContent(.skills)
            tabContent(.logs)
            tabContent(.playground)
            tabContent(.settings)
        }
    }

    @ViewBuilder
    private func tabContent(_ tab: DashboardTab) -> some View {
        if visitedTabs.contains(tab) {
            let active = model.selectedTab == tab
            Group {
                switch tab {
                case .overview: OverviewView()
                case .providers: ProvidersView()
                case .models: ModelsView()
                case .routes: RoutesView()
                case .agents: AgentsView()
                case .mcp: MCPView()
                case .skills: SkillsView()
                case .logs: UsageLogsView()
                case .playground: PlaygroundView()
                case .settings: SettingsView()
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .opacity(active ? 1 : 0)
            .allowsHitTesting(active)
            .accessibilityHidden(!active)
        }
    }
}

private struct BrandedSidebar: View {
    @EnvironmentObject private var model: DashboardModel
    @Environment(\.colorScheme) private var scheme

    private var collapsed: Bool { model.sidebarCollapsed }
    private var paused: Bool { model.health?.paused ?? false }
    private var versionLabel: String {
        let v = (model.health?.version ?? model.config?.version ?? "").trimmingCharacters(in: .whitespaces)
        return v.isEmpty ? "" : "v\(v.hasPrefix("v") ? String(v.dropFirst()) : v)"
    }

    var body: some View {
        VStack(spacing: 0) {
            if collapsed {
                VStack(spacing: 8) {
                    Button {
                        model.pendingSettingsSection = "about"
                        model.selectedTab = .settings
                    } label: {
                        brandIcon(size: 36)
                            .overlay(alignment: .bottomTrailing) {
                                Circle()
                                    .fill(paused ? LapwingTheme.amber : LapwingTheme.emerald)
                                    .frame(width: 9, height: 9)
                                    .overlay(Circle().stroke(LapwingTheme.panel(scheme), lineWidth: 2))
                            }
                    }
                    .buttonStyle(.plain)

                    Button {
                        withAnimation(.easeInOut(duration: 0.18)) { model.sidebarCollapsed.toggle() }
                    } label: {
                        Image(systemName: "sidebar.left")
                            .font(.system(size: 12))
                            .foregroundStyle(LapwingTheme.mutedText(scheme))
                            .padding(4)
                    }
                    .buttonStyle(.plain)
                    .help("Expand sidebar")
                }
                .padding(.top, 16)
                .padding(.bottom, 10)
            } else {
                HStack(spacing: 9) {
                    Button {
                        model.pendingSettingsSection = "about"
                        model.selectedTab = .settings
                    } label: {
                        brandIcon(size: 34)
                    }
                    .buttonStyle(.plain)

                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 4) {
                            HStack(spacing: 0) {
                                Text("Open")
                                    .font(.system(size: 15, weight: .bold))
                                    .foregroundStyle(LapwingTheme.text900(scheme))
                                Text("Lapwing")
                                    .font(.system(size: 15, weight: .bold))
                                    .foregroundStyle(LapwingTheme.accentBlue(scheme))
                            }
                            Spacer(minLength: 2)
                            Button {
                                withAnimation(.easeInOut(duration: 0.18)) { model.sidebarCollapsed.toggle() }
                            } label: {
                                Image(systemName: "sidebar.left")
                                    .font(.system(size: 12))
                                    .foregroundStyle(LapwingTheme.mutedText(scheme))
                                    .padding(3)
                            }
                            .buttonStyle(.plain)
                            .help("Collapse sidebar")
                        }
                        HStack(spacing: 4) {
                            Circle()
                                .fill(paused ? LapwingTheme.amber : LapwingTheme.emerald)
                                .frame(width: 6, height: 6)
                            Text(model.t("nav.title_sub", fallback: "Local AI Gateway"))
                                .font(.system(size: 10.5, weight: .medium))
                                .foregroundStyle(LapwingTheme.mutedText(scheme))
                                .lineLimit(1)
                            if !versionLabel.isEmpty {
                                Button {
                                    model.pendingSettingsSection = "about"
                                    model.selectedTab = .settings
                                } label: {
                                    Text(versionLabel)
                                        .font(.system(size: 9.5, weight: .medium, design: .monospaced))
                                        .foregroundStyle(LapwingTheme.text500(scheme))
                                        .padding(.horizontal, 4)
                                        .padding(.vertical, 1.5)
                                        .background(RoundedRectangle(cornerRadius: 4).fill(LapwingTheme.slate100(scheme)))
                                        .overlay(RoundedRectangle(cornerRadius: 4).strokeBorder(LapwingTheme.border(scheme), lineWidth: 0.75))
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                }
                .padding(.horizontal, 14)
                .padding(.top, 16)
                .padding(.bottom, 12)
            }

            ScrollView(.vertical, showsIndicators: false) {
                VStack(spacing: 3) {
                    ForEach(DashboardTab.allCases) { tab in
                        navButton(tab)
                    }
                }
                .padding(.horizontal, collapsed ? 8 : 12)
                .padding(.vertical, 8)
            }
            Spacer(minLength: 0)
        }
        .frame(width: collapsed ? 76 : 236)
        .frame(maxHeight: .infinity)
        .background(LapwingTheme.panel(scheme))
    }

    @ViewBuilder
    private func brandIcon(size: CGFloat) -> some View {
        if let nsImg = LapwingTheme.loadAppIcon() {
            Image(nsImage: nsImg)
                .resizable()
                .aspectRatio(contentMode: .fit)
                .frame(width: size, height: size)
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        } else {
            ZStack {
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(LapwingTheme.brandBlue.opacity(0.2))
                Image(systemName: "bird.fill")
                    .font(.system(size: size * 0.5))
                    .foregroundStyle(LapwingTheme.brandBlue)
            }
            .frame(width: size, height: size)
        }
    }

    private func navButton(_ tab: DashboardTab) -> some View {
        let active = model.selectedTab == tab
        let label = model.t(tab.l10nKey, fallback: tab.fallbackTitle)
        return Button {
            model.selectedTab = tab
        } label: {
            Group {
                if collapsed {
                    VStack(spacing: 4) {
                        Image(systemName: tab.symbol)
                            .font(.system(size: 15, weight: active ? .semibold : .regular))
                        Text(model.t(tab.shortL10nKey, fallback: tab.fallbackTitle))
                            .font(.system(size: 10, weight: active ? .semibold : .medium))
                            .lineLimit(1)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 7)
                } else {
                    HStack(spacing: 11) {
                        Image(systemName: tab.symbol)
                            .font(.system(size: 13.5, weight: active ? .semibold : .regular))
                            .frame(width: 18)
                        Text(label)
                            .font(.system(size: 12.5, weight: active ? .semibold : .medium))
                            .lineLimit(1)
                        Spacer(minLength: 0)
                    }
                    .padding(.horizontal, 13)
                    .padding(.vertical, 9)
                }
            }
            .foregroundStyle(active ? LapwingTheme.activeNavFG(scheme) : LapwingTheme.text500(scheme))
            .background(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(active ? LapwingTheme.activeNavBG(scheme) : Color.clear)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(collapsed ? label : "")
    }
}
