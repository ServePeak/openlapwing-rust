import AppKit
import Foundation
import LapwingClient
import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var model: DashboardModel
    @AppStorage("LAPWING_LOCALE") private var locale = "en"
    @State private var passphrase = ""
    @State private var includeSecrets = false
    @State private var applyDeviceSettings = true
    @State private var backupMessage = ""

    private var device: DeviceConfig? { model.config?.config }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Settings").font(.largeTitle.bold())

                GroupBox("Device") {
                    Grid(alignment: .leading, horizontalSpacing: 20, verticalSpacing: 6) {
                        GridRow { Text("Port"); Text(device?.port ?? "—") }
                        GridRow { Text("Proxy"); Text(device?.proxyURL?.isEmpty == false ? device!.proxyURL! : "—") }
                        GridRow { Text("Retention (days)"); Text(device?.logRetentionDays.map(String.init) ?? "—") }
                        GridRow { Text("Default model"); Text(device?.defaultModel ?? "—") }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }

                GroupBox("Language") {
                    Picker("Language", selection: $locale) {
                        ForEach(L10n.supportedLocales, id: \.self) { code in
                            Text(code).tag(code)
                        }
                    }
                    .frame(width: 220)
                    .padding(6)
                }

                GroupBox("Encrypted Backup") {
                    VStack(alignment: .leading, spacing: 8) {
                        SecureField("Passphrase", text: $passphrase)
                            .frame(width: 320)
                        Toggle("Include secrets", isOn: $includeSecrets)
                        Toggle("Apply device settings on import", isOn: $applyDeviceSettings)
                        HStack {
                            Button("Export…") { Task { await exportBackup() } }
                            Button("Import…") { Task { await importBackup() } }
                        }
                        if !backupMessage.isEmpty {
                            Text(backupMessage).font(.callout).foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }

                if let message = model.statusMessage {
                    Text(message).foregroundStyle(.secondary)
                }
            }
            .padding(24)
        }
        .dashboardToolbar()
    }

    @MainActor
    private func exportBackup() async {
        guard let result = await model.exportBackup(passphrase: passphrase, includeSecrets: includeSecrets) else {
            backupMessage = model.errorMessage ?? "Export failed"
            return
        }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = result.filename
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            try result.content.write(to: url, atomically: true, encoding: .utf8)
            backupMessage = "Exported to \(url.lastPathComponent)"
        } catch {
            backupMessage = error.localizedDescription
        }
    }

    @MainActor
    private func importBackup() async {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            let content = try String(contentsOf: url, encoding: .utf8)
            if let result = await model.importBackup(
                content: content,
                passphrase: passphrase,
                applyDeviceSettings: applyDeviceSettings
            ) {
                backupMessage = result.message ?? "Imported \(result.providerCount ?? 0) providers"
            } else {
                backupMessage = model.errorMessage ?? "Import failed"
            }
        } catch {
            backupMessage = error.localizedDescription
        }
    }
}
