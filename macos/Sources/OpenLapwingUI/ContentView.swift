import LapwingClient
import SwiftUI

struct ContentView: View {
    @EnvironmentObject private var model: DashboardModel

    var body: some View {
        NavigationSplitView {
            List(DashboardTab.allCases, selection: $model.selectedTab) { tab in
                Label(tab.title, systemImage: tab.symbol).tag(tab)
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 170, ideal: 190)
        } detail: {
            VStack(spacing: 0) {
                if let error = model.errorMessage {
                    HStack {
                        Image(systemName: "exclamationmark.triangle")
                        Text(error).lineLimit(3)
                        Spacer()
                    }
                    .padding(8)
                    .background(Color.red.opacity(0.12))
                }
                detailView
            }
        }
    }

    @ViewBuilder
    private var detailView: some View {
        switch model.selectedTab {
        case .overview: OverviewView()
        case .providers: ProvidersView()
        case .models: ModelsView()
        case .routes: RoutesView()
        case .logs: LogsView()
        case .settings: SettingsView()
        }
    }
}

struct LoadingToolbar: ViewModifier {
    @EnvironmentObject private var model: DashboardModel

    func body(content: Content) -> some View {
        content.toolbar {
            ToolbarItem(placement: .automatic) {
                Button {
                    Task { await model.reloadAll() }
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(model.isBusy)
            }
        }
    }
}

extension View {
    func dashboardToolbar() -> some View { modifier(LoadingToolbar()) }
}
