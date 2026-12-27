import AppKit
import Darwin
import LapwingClient
import SwiftUI

extension Notification.Name {
    static let lapwingOpenSettings = Notification.Name("lapwing.openSettings")
    static let lapwingNavigateTab = Notification.Name("lapwing.navigateTab")
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var parentExitSource: DispatchSourceProcess?
    private var parentTrayPID: pid_t?

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Spawned as a helper executable from the tray; promote to regular app
        // and activate so the window always comes to the front.
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
        if let icon = LapwingTheme.loadAppIcon() {
            NSApp.applicationIconImage = icon
        }
        watchParentTrayIfNeeded()
        DispatchQueue.main.async {
            if let window = NSApp.windows.first {
                window.setContentSize(NSSize(width: 1320, height: 860))
                window.center()
            }
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        parentExitSource?.cancel()
        parentExitSource = nil
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    /// Exit automatically if the parent tray process terminates (even via SIGKILL).
    private func watchParentTrayIfNeeded() {
        guard let raw = ProcessInfo.processInfo.environment["LAPWING_TRAY_PID"],
              let pid = pid_t(raw),
              pid > 1
        else { return }
        parentTrayPID = pid
        if kill(pid, 0) != 0 && errno == ESRCH {
            NSApp.terminate(nil)
            return
        }
        let source = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit, queue: .main)
        source.setEventHandler {
            NSApp.terminate(nil)
        }
        source.resume()
        parentExitSource = source
    }
}

@main
struct LapwingUIApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @StateObject private var model = DashboardModel()

    var body: some Scene {
        WindowGroup("OpenLapwing — Local AI Gateway") {
            ContentView()
                .environmentObject(model)
                .frame(minWidth: 1080, minHeight: 700)
                .onAppear { model.start() }
        }
        .defaultSize(width: 1320, height: 860)
        .commands {
            CommandGroup(replacing: .appSettings) {
                Button("Settings…") {
                    NotificationCenter.default.post(name: .lapwingOpenSettings, object: nil)
                }
                .keyboardShortcut(",", modifiers: .command)
            }
            CommandMenu("Navigate") {
                ForEach(Array(DashboardTab.allCases.prefix(9).enumerated()), id: \.offset) { idx, tab in
                    Button(tab.fallbackTitle) {
                        NotificationCenter.default.post(name: .lapwingNavigateTab, object: tab)
                    }
                    .keyboardShortcut(KeyEquivalent(Character("\(idx + 1)")), modifiers: .command)
                }
            }
        }
    }
}
