import AppKit
import Darwin
import LapwingClient
import SwiftUI

extension Notification.Name {
    static let lapwingOpenSettings = Notification.Name("lapwing.openSettings")
    static let lapwingNavigateTab = Notification.Name("lapwing.navigateTab")
}

final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private static let showDashboardNotification = Notification.Name("com.openlapwing.showDashboard")
    private static let quitAllNotification = Notification.Name("com.openlapwing.quitAll")

    private var parentExitSource: DispatchSourceProcess?
    private var parentTrayPID: pid_t?
    private weak var mainWindow: NSWindow?

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Spawned as a helper executable from the tray; promote to regular app
        // and activate so the window always comes to the front.
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
        if let icon = LapwingTheme.loadAppIcon() {
            NSApp.applicationIconImage = icon
        }
        DistributedNotificationCenter.default().addObserver(
            self,
            selector: #selector(handleShowDashboard(_:)),
            name: Self.showDashboardNotification,
            object: nil
        )
        watchParentTrayIfNeeded()
        DispatchQueue.main.async {
            if let window = NSApp.windows.first {
                self.mainWindow = window
                window.delegate = self
                window.setContentSize(NSSize(width: 1320, height: 860))
                window.center()
            }
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        DistributedNotificationCenter.default().removeObserver(self)
        parentExitSource?.cancel()
        parentExitSource = nil
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Explicit Quit (Cmd+Q / Dock right-click Quit): ask the tray to shut down
        // both the gateway daemon and itself. (No-op if the tray initiated shutdown.)
        if parentTrayPID != nil {
            DistributedNotificationCenter.default().postNotificationName(
                Self.quitAllNotification,
                object: nil,
                userInfo: nil,
                deliverImmediately: true
            )
        }
        return .terminateNow
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        showDashboard()
        return true
    }

    /// Clicking the red close button hides the UI to the background while keeping
    /// the menu-bar tray and gateway daemon alive.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        sender.orderOut(nil)
        NSApp.setActivationPolicy(.accessory)
        return false
    }

    @objc private func handleShowDashboard(_ notification: Notification) {
        DispatchQueue.main.async { [weak self] in
            self?.showDashboard()
        }
    }

    private func showDashboard() {
        NSApp.setActivationPolicy(.regular)
        if let icon = LapwingTheme.loadAppIcon() {
            NSApp.applicationIconImage = icon
        }
        if let window = mainWindow ?? NSApp.windows.first {
            mainWindow = window
            window.delegate = self
            window.makeKeyAndOrderFront(nil)
        }
        NSApp.activate(ignoringOtherApps: true)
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
